//! The debug session in the App, as `app/run.rs` is for tasks: `debug.start` chooses a configuration and an
//! adapter off the main thread and starts a `DapClient`; `debug.stop` stops it; a replacing start, a root
//! switch and a quit end it gracefully. The machine (`dap::session`) and the driver (`dap::client`) own every
//! ordering rule of the protocol, so this file decides only which session is current.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::task::JoinHandle;

use super::App;
use super::msg::GotoTarget;
use crate::actions::{Action, DebugAction, PaletteKind};
use crate::dap::build::{Artifact, BuildTags, drive_build};
use crate::dap::client::{
    DapClient, DialAddr, ListenAddr, SHUTDOWN_LIMIT, accept_conn, dial_conn, listen_local, parse_address, parse_listening,
};
use crate::dap::config::{
    AdapterConfig, DebugBlock, DebugConfig, LaunchVars, PICK_PROCESS, Prepared, SOCKET_VAR, StartRequest, Transport, choose_adapter,
    default_block, fill_artifact, fill_socket, load_debug_blocks, needs_artifact, process_env, resolve_build, resolve_launch, test_block,
};
use crate::dap::console::{ConsoleGate, MAX_QUEUED, forward_output, spawn_console};
use crate::dap::disasm::{DISASM_COUNT, DisasmRow};
use crate::dap::launch_json;
use crate::dap::panel::{BuildStage, DebugTab, FrameRow, MAX_WATCHES};
use crate::dap::procs;
use crate::dap::protocol::{
    Breakpoint, BreakpointEvent, Capabilities, DisassembleBody, DisassembledInstruction, EvaluateBody, ExceptionFilter, OutputEvent, Scope,
    ScopesBody, StackFrame, StackTraceBody, StoppedEvent, Thread, ThreadsBody, Variable, VariablesBody, body_of,
};
use crate::dap::session::{
    CONNECT_WAIT, Command, DapTag, Phase, ResumeKind, SessionId, SessionSpec, SourceBreakpoint, SourceBreakpoints, TagKind, chosen_filters,
};
use crate::dap::vars::{MAX_CHILDREN, UNPAGED_LIMIT, VarItem, scopes_to_open};
use crate::dap::{DapBody, DapMsg};
use crate::editor::buffer::{BpState, BpVerdict, BreakpointMark, BreakpointSpec};
use crate::editor::{BreakpointEntry, Editor, ExecutionPoint};
use crate::event::{AppMsg, Effect, Level};
use crate::lsp::client::{Conn, LineTap, spawn_logged, spawn_logged_tapped, spawn_process, spawn_tied_to_thread};
use crate::run::caret::RustTest;
use crate::run::matcher::{Link, RunLine, Severity};
use crate::run::process::{RunEnd, Spec, clean};
use crate::run::{Origin, RunTask, load_tasks};
use crate::ui::dialog::{BreakpointField, Dialog, DialogId};
use crate::ui::focus::{PanelId, ToolWindowId};
use crate::ui::menu::{ContextMenu, MenuItem};
use crate::ui::palette::{BreakpointItem, ExceptionFilterItem, ProcessItem, Source, display_path};
use crate::util::fs::expand_tilde;
use crate::util::proc::kill_group;
use crate::util::text::quote_word;
use crate::workspace::SavedFilter;

/// The adapter of a `client-addr` transport: listens on a private unix socket, starts `adapter.command` with
/// `${socket}` filled in, and returns a `Conn` at once. `on_fail` gets the toast text when nobody connects within
/// `wait` or the accept fails. A failure before the return leaves no directory and no process.
fn connect_client_addr(
    adapter: &AdapterConfig,
    root: &Path,
    wait: Duration,
    on_fail: impl FnOnce(String) + Send + 'static,
) -> std::io::Result<Conn> {
    if !adapter.command.iter().any(|w| w.contains(SOCKET_VAR)) {
        return Err(std::io::Error::other(format!("transport = \"client-addr\" needs {SOCKET_VAR} in the command")));
    }
    let (listener, dir) = listen_local()?;
    let path = dir.socket();
    let command = fill_socket(&adapter.command, &path.to_string_lossy()).expect("the command holds the variable");
    let child = spawn_logged(&adapter.name, &command, root)?;
    let name = adapter.name.clone();
    Ok(accept_conn(listener, dir, Some(child), wait, move |why| on_fail(format!("Debug adapter '{name}' {why}"))))
}

/// The adapter of a `listen` transport: starts `adapter.command`, then dials `adapter.address` or the address the command prints
/// (the first line of stdout or stderr that `parse_listening` accepts), and returns a `Conn` at once. `on_fail` gets the toast text
/// when no address comes or nobody accepts within `wait`. The `ListenAddr` is set once the dial has succeeded.
fn connect_listen(
    adapter: &AdapterConfig,
    root: &Path,
    wait: Duration,
    on_fail: impl FnOnce(String) + Send + 'static,
) -> std::io::Result<(Conn, ListenAddr)> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let child = match &adapter.address {
        Some(text) => {
            let addr = parse_address(text).ok_or_else(|| std::io::Error::other(bad_address(text)))?;
            let child = spawn_logged(&adapter.name, &adapter.command, root)?;
            let _ = tx.send(addr);
            child
        }
        None => {
            // The tap holds the only sender: it drops when both output streams end, which fails the dial at once.
            let sender = std::sync::Mutex::new(Some(tx));
            let tap: LineTap = Arc::new(move |line| {
                if let Some(addr) = parse_listening(line)
                    && let Some(tx) = sender.lock().ok().and_then(|mut s| s.take())
                {
                    let _ = tx.send(addr);
                }
            });
            spawn_logged_tapped(&adapter.name, &adapter.command, root, tap)?
        }
    };
    let resolved = ListenAddr::default();
    let name = adapter.name.clone();
    let conn = dial_conn(rx, Some(child), wait, resolved.clone(), move |t| on_fail(format!("Debug adapter '{name}' {t}")));
    Ok((conn, resolved))
}

fn bad_address(text: &str) -> String {
    format!("address = \"{text}\" is not host:port, [v6]:port, unix:/path or /path")
}

/// How adapters are reached: processes, or in-process fakes in tests.
#[derive(Default)]
enum Connector {
    #[default]
    Process,
    #[cfg(test)]
    Fake(Box<dyn FnMut() -> std::io::Result<Conn> + Send>),
}

/// The live session. Gone from `DebugState` as soon as it ends or is replaced, so its later messages are dropped.
pub(super) struct Live {
    pub(super) id: SessionId,
    /// The `AdapterConfig` name: the key of the saved exception filters.
    pub(super) adapter: String,
    /// `launch` or `attach`: an attach is detached, not killed, and ends with its own text.
    pub(super) request: StartRequest,
    /// What the start check says when the program shows no sign.
    pub(super) not_started: String,
    pub(super) client: DapClient,
    pub(super) phase: Phase,
    pub(super) exit_code: Option<i64>,
    /// A user Stop: its end is reported as a stop, without the exit code gdb makes up for a killed program.
    pub(super) stop_requested: bool,
    /// What the adapter was last told, per source, as sent: never an empty list, a cleared source leaves it.
    pub(super) sent: BTreeMap<PathBuf, Vec<SourceBreakpoint>>,
    /// gdb's wire quirks, handled by `wire_breakpoints`: a line end after a log message, and a hit count N sent as N-1
    /// hits to skip.
    pub(super) gdb_wire: bool,
    /// The breakpoints of the start that gdb has yet to speak of: `sent` at launch, less each pair `early_gdb_line` took.
    pub(super) early: BTreeMap<PathBuf, Vec<usize>>,
    /// The marks still pending at the first stop or the exit have been told to the Console. A session tree tells none: a
    /// mark pending in one process may be placed by one that starts later (yman 500).
    pub(super) told_unplaced: bool,
    /// A session under gdb whose program has shown no sign yet: see debug_start_answer.
    pub(super) start_unproven: bool,
    /// The sources in `sent` that had an open buffer at the last comparison.
    pub(super) open: BTreeSet<PathBuf>,
    /// The epoch of the last `Stopped` or `Running`; the tag of the requests the App makes.
    pub(super) epoch: u64,
    /// The program's output goes to the Console thread; dropping this ends it after it flushed what it holds.
    pub(super) console: std::sync::mpsc::Sender<OutputEvent>,
    /// The bytes of `output` events not yet fed to the Console thread; `dap_msg` gives back a line it hides.
    pub(super) gate: Arc<ConsoleGate>,
    /// What is known of the adapter, since no capability tells: true when `start` and `count` are checked to
    /// bound its answer, so a hint above `UNPAGED_LIMIT` may be asked. Only gdb is.
    pub(super) trusted_paging: bool,
    /// Run to Cursor, from Alt+F9 until the next stop: see `debug_run_to_cursor`.
    pub(super) run_to: Option<RunTo>,
    /// Open from the answer that placed a fresh temporary breakpoint to the next stop.
    pub(super) run_to_quiet: Option<RunToQuiet>,
    /// The adapter's memory, watched once a second.
    pub(super) mem: MemWatch,
    /// The last resume was an instruction step: its stop shows the top frame, source or not.
    pub(super) instruction_step: bool,
    /// The resume asked for is an instruction step; `instruction_step` takes it once the step is sent (`Running`).
    pub(super) instruction_wanted: bool,
    /// The address a `listen` adapter was dialed at, set once the dial succeeded; `None` for any other transport.
    /// A child holds a clone of its root's.
    pub(super) listen: Option<ListenAddr>,
    /// The session that asked for this one with `startDebugging`; `None` for the root.
    pub(super) parent: Option<SessionId>,
    /// What the session list calls it: the run configuration's name for the root, the child's `configuration.name`.
    pub(super) name: String,
    /// The last stop, shown again when the session is selected; cleared by `Running`.
    pub(super) last_stop: Option<StoppedEvent>,
    /// `Command::Stop` was sent to this session by a user Stop of the tree.
    pub(super) stop_sent: bool,
}

/// One row of the session tree.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct SessionRow {
    pub(super) id: SessionId,
    pub(super) depth: usize,
    pub(super) name: String,
    pub(super) phase: Phase,
    pub(super) selected: bool,
}

/// Where a child session dials: the request's `connect` `{host, port}` (debugpy) when well formed, else the address the
/// root's `listen` adapter was dialed at (js-debug), else nowhere. A malformed `connect` counts as absent.
fn child_address(configuration: &Value, listen: Option<&ListenAddr>) -> Option<DialAddr> {
    let connect = &configuration["connect"];
    let host = connect["host"].as_str().filter(|h| !h.is_empty());
    let port = connect["port"].as_u64().filter(|p| (1..=65535).contains(p));
    if let (Some(host), Some(port)) = (host, port) {
        return Some(DialAddr::Tcp(if host.contains(':') { format!("[{host}]:{port}") } else { format!("{host}:{port}") }));
    }
    listen.and_then(|l| l.get().cloned())
}

/// The adapter's `VmRSS` at which one Warn is raised: gdb passes it under a program that floods its output.
pub(super) const MEM_WARN_BYTES: u64 = 1 << 30;
/// How often the adapter's memory is read.
pub(super) const MEM_EVERY: Duration = Duration::from_secs(1);

/// The adapter's memory, watched once a second; per session, since `Live` is.
#[derive(Default)]
pub(super) struct MemWatch {
    next: Option<Instant>,
    asking: bool,
    warned: bool,
}

impl MemWatch {
    /// Whether to read now: not while a read is in flight, and not before `next`. Marks the read as asked and sets
    /// `next = now + MEM_EVERY`.
    fn ask(&mut self, now: Instant) -> bool {
        if self.asking || self.next.is_some_and(|t| now < t) {
            return false;
        }
        self.asking = true;
        self.next = Some(now + MEM_EVERY);
        true
    }

    /// A reading came back: clears `asking`. `Some(bytes)` only for the first one at or above `MEM_WARN_BYTES`.
    fn answered(&mut self, kb: Option<u64>) -> Option<u64> {
        self.asking = false;
        let bytes = kb?.saturating_mul(1024);
        if self.warned || bytes < MEM_WARN_BYTES {
            return None;
        }
        self.warned = true;
        Some(bytes)
    }
}

/// `VmRSS` in kB from the text of `/proc/<pid>/status`; `None` when the line is missing or malformed.
fn vm_rss_kb(status: &str) -> Option<u64> {
    let rest = status.lines().find_map(|l| l.strip_prefix("VmRSS:"))?;
    rest.split_whitespace().next()?.parse().ok()
}

/// Run to Cursor's temporary `setBreakpoints` entry: never a mark, never in `Live::sent`.
pub(super) struct RunTo {
    pub(super) source: PathBuf,
    /// 0-based, the caret's line: every request of `source` carries a plain entry here, in place of a mark's.
    pub(super) line: usize,
    /// `Live::epoch` when it was asked: the answer resumes only from that same pause.
    pub(super) epoch: u64,
    /// The adapter placed it; it stays until the next stop or the end.
    pub(super) answered: bool,
}

/// gdb's own Console lines about a fresh Run to Cursor breakpoint, which come just after its answer.
pub(super) struct RunToQuiet {
    pub(super) id: i64,
    pub(super) source: PathBuf,
    /// 0-based, as requested.
    pub(super) line: usize,
}

/// `entries` (lines ascending, one per line) with a plain entry on `line`, in place of one already there.
fn with_run_to(mut entries: Vec<SourceBreakpoint>, line: usize) -> Vec<SourceBreakpoint> {
    entries.retain(|b| b.line != line);
    let at = entries.partition_point(|b| b.line < line);
    entries.insert(at, SourceBreakpoint::at(line));
    entries
}

/// Whether `output` is one of gdb's lines about the quiet window's breakpoint, as `early_gdb_line` does for the start's:
/// `Breakpoint <id> at 0x<hex>: file <name>, line <n>.` when it is placed, else `No compiled code for line <n> in file
/// "<path>".` or `No source file named <path>.` with `Breakpoint <id> (-source <path> -line <n>) pending.`. `output` as
/// sent, with its `\n`. Anything else is the Console's, so another wording or another id shows as gdb wrote it.
fn run_to_gdb_line(output: &str, quiet: &RunToQuiet) -> bool {
    let Some(text) = output.strip_suffix('\n') else { return false };
    let text = text.strip_prefix("\u{274c}\u{fe0f} ").unwrap_or(text);
    let path = quiet.source.to_string_lossy();
    let n = quiet.line + 1;
    if text == format!("No compiled code for line {n} in file \"{path}\".")
        || text == format!("No source file named {path}.")
        || text == format!("Breakpoint {} (-source {path} -line {n}) pending.", quiet.id)
    {
        return true;
    }
    let Some(rest) = text.strip_prefix(&format!("Breakpoint {} at 0x", quiet.id)) else { return false };
    let hex = rest.bytes().take_while(|b| b.is_ascii_hexdigit()).count();
    let Some((_, line)) = rest[hex..].strip_prefix(": file ").filter(|_| hex > 0).and_then(|r| r.rsplit_once(", line ")) else {
        return false;
    };
    line.strip_suffix('.').is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()))
}

/// Kills the build's process group when dropped: a replace, a Stop, a root switch, a quit, or the app going.
/// The id is 0 once the leader is reaped, so a reused id is never signalled.
struct BuildGroup(Arc<AtomicU32>);

impl Drop for BuildGroup {
    fn drop(&mut self) {
        kill_group(self.0.load(Ordering::SeqCst));
    }
}

/// A build step that is running; its `DebugBuilt` is what ends the stage.
struct Building {
    _group: BuildGroup,
    prepared: Prepared,
    session: SessionId,
    /// The build words ask for Cargo's JSON stream, so a build without an executable is not a missing flag.
    json: bool,
}

/// A finished build that made several executables, waiting for the user to pick one.
struct Choice {
    prepared: Prepared,
    session: SessionId,
    artifacts: Vec<Artifact>,
    /// The dialog was opened.
    offered: bool,
}

/// What the inline values on screen were built from; when it changes, they are built again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct InlineKey {
    seq: u64,
    loaded: usize,
    buffer: crate::editor::buffer::BufferId,
    version: u64,
    line: usize,
    /// `InlineExtra::revision`: the members arrived.
    extra: u64,
}

/// The C++ members of the frame's `this`, asked once per selection seq (yman 487).
#[derive(Default)]
struct InlineExtra {
    /// Selection seq these belong to; another seq resets them.
    seq: u64,
    /// Bumped by every answer, so `InlineKey` changes and the labels are rebuilt.
    revision: u64,
    members: Members,
    /// The member expressions asked, in ask order; `None` until answered or when the answer shows nothing.
    evals: Vec<(String, Option<String>)>,
    /// How many leading `evals` were sent; the rest stay unsent past `INLINE_EVAL_CAP`.
    sent: usize,
    /// Buffer, version and frame line of the last collection of `evals`, so the tick does not reparse.
    expr_key: Option<(crate::editor::buffer::BufferId, u64, usize)>,
}

/// Member-expression `evaluate`s sent per selection seq, failed ones included; `*this` does not count.
const INLINE_EVAL_CAP: usize = 16;

#[derive(Default)]
enum Members {
    #[default]
    Unasked,
    Asked,
    Loaded(Vec<(String, String)>),
    Failed,
}

/// The text an answer shows: a value as is, `{…}` for a container with no text, nothing for a leaf with none.
fn shown_value(value: &str, reference: i64) -> Option<String> {
    if !value.is_empty() {
        Some(var_text(value))
    } else if reference > 0 {
        Some("{…}".to_string())
    } else {
        None
    }
}

#[derive(Default)]
pub struct DebugState {
    /// The selected session; the readers of the one session work on it.
    session: Option<Live>,
    /// The rest of the session tree, ascending id.
    parked: Vec<Live>,
    /// The key of the inline values now in a buffer.
    inline: Option<InlineKey>,
    /// The members of `this` for the inline values.
    inline_extra: InlineExtra,
    /// The last `SessionId` handed out.
    next_id: u64,
    /// How long a `client-addr` adapter has to connect, and how long a `listen` or child-session dial retries; `None` is
    /// `CONNECT_WAIT`. Tests shorten it.
    connect_wait: Option<Duration>,
    /// `debug.start`s so far; only the newest one's `DebugReady` is used.
    seq: u64,
    /// A `DebugReady` of the current seq is on its way.
    starting: bool,
    /// The end of what is stopping or preparing: a new start waits for it, so two adapters never overlap.
    retiring: Option<JoinHandle<()>>,
    /// Sessions taken out of a tree that lives on, with their Console gate: their output still on the bus gives its charge back to it.
    gone: Vec<(SessionId, std::sync::Weak<ConsoleGate>)>,
    connector: Connector,
    /// The Debug window was shown by a first start in this run; a later start leaves it as the user has it.
    window_shown: bool,
    building: Option<Building>,
    choice: Option<Choice>,
    /// The read the debugger is waiting for, as a ticket and a 0-based line: the newest stop's or choice's, if it needed one.
    /// A read with another ticket is over, and `debug_file_loaded` drops it. Never `App::pending_goto`, which is the user's.
    view: Option<(u64, usize)>,
    /// The last ticket handed out.
    next_view: u64,
    /// The Evaluate dialog's check `Add to watches`, as the user left it.
    add_watch: bool,
    /// Each adapter's exception filters as it last declared them, with the user's choices; per root, saved with the session.
    pub(crate) exception_filters: BTreeMap<String, Vec<SavedFilter>>,
    /// The open Attach to Process picker's callback.
    pick: Option<Pick>,
    /// `debug_pick_process` calls so far; only the newest one's list is shown.
    pick_seq: u64,
    /// `ptrace_scope` as the newest process list read it.
    ptrace_scope: Option<u8>,
}

/// What runs with the pid chosen in Attach to Process.
pub(crate) type PidCallback = Box<dyn FnOnce(&mut App, u32) + Send>;

struct Pick {
    seq: u64,
    then: PidCallback,
}

impl DebugState {
    /// A session is live and not over.
    pub fn active(&self) -> bool {
        self.phase().is_some_and(|p| p != Phase::Ended)
    }

    /// `debug.start` waits for its choice of adapter.
    pub fn starting(&self) -> bool {
        self.starting
    }

    pub fn suspended(&self) -> bool {
        self.phase() == Some(Phase::Suspended)
    }

    /// The inline extras of selection seq `seq`; another seq's are dropped.
    fn inline_extra_for(&mut self, seq: u64) -> &mut InlineExtra {
        if self.inline_extra.seq != seq {
            self.inline_extra = InlineExtra { seq, ..InlineExtra::default() };
        }
        &mut self.inline_extra
    }

    pub fn phase(&self) -> Option<Phase> {
        self.session.as_ref().map(|l| l.phase)
    }

    pub fn send(&self, cmd: Command) {
        if let Some(live) = &self.session {
            live.client.send(cmd);
        }
    }

    /// Every live session of the tree: the selected one, then the parked ones.
    pub(super) fn lives(&self) -> impl Iterator<Item = &Live> {
        self.session.iter().chain(self.parked.iter())
    }

    pub(super) fn lives_mut(&mut self) -> impl Iterator<Item = &mut Live> {
        self.session.iter_mut().chain(self.parked.iter_mut())
    }

    pub(super) fn live(&self, id: SessionId) -> Option<&Live> {
        self.lives().find(|l| l.id == id)
    }

    fn live_mut(&mut self, id: SessionId) -> Option<&mut Live> {
        self.lives_mut().find(|l| l.id == id)
    }

    /// The session the tree was started with.
    fn root(&self) -> Option<&Live> {
        self.lives().find(|l| l.parent.is_none())
    }

    /// Takes the session `id` and all below it out of the tree, deepest first, a higher id first among equals, `id` last.
    fn take_subtree(&mut self, id: SessionId) -> Vec<Live> {
        let parents: Vec<(SessionId, Option<SessionId>)> = self.lives().map(|l| (l.id, l.parent)).collect();
        let below = |mut at: Option<SessionId>| {
            while let Some(p) = at {
                if p == id {
                    return true;
                }
                at = parents.iter().find(|(i, _)| *i == p).and_then(|(_, q)| *q);
            }
            false
        };
        let doomed: Vec<SessionId> = parents.iter().filter(|(i, p)| *i == id || below(*p)).map(|(i, _)| *i).collect();
        let mut taken: Vec<Live> = Vec::new();
        if self.session.as_ref().is_some_and(|l| doomed.contains(&l.id)) {
            taken.extend(self.session.take());
        }
        let (gone, kept): (Vec<Live>, Vec<Live>) = std::mem::take(&mut self.parked).into_iter().partition(|l| doomed.contains(&l.id));
        self.parked = kept;
        taken.extend(gone);
        let depth = |l: &Live| {
            let (mut d, mut at) = (0, l.parent);
            while let Some(p) = at {
                d += 1;
                at = parents.iter().find(|(i, _)| *i == p).and_then(|(_, q)| *q);
            }
            d
        };
        taken.sort_by_key(|l| (std::cmp::Reverse(depth(l)), std::cmp::Reverse(l.id.0)));
        self.gone.retain(|(_, g)| g.strong_count() > 0);
        self.gone.extend(taken.iter().map(|l| (l.id, Arc::downgrade(&l.gate))));
        taken
    }

    /// Gives back to the gate of a session taken out of the tree what `e` of it was charged.
    fn release_gone(&self, id: SessionId, e: &OutputEvent) {
        if let Some(g) = self.gone.iter().find(|(i, _)| *i == id).and_then(|(_, g)| g.upgrade()) {
            g.release(e);
        }
    }

    /// Takes the whole tree, deepest first, a higher id first among equals, the root last.
    fn take_tree(&mut self) -> Vec<Live> {
        self.gone.clear();
        let all: Vec<Live> = self.session.take().into_iter().chain(std::mem::take(&mut self.parked)).collect();
        let depth = |l: &Live| {
            let (mut d, mut at) = (0, l.parent);
            while let Some(p) = at {
                d += 1;
                at = all.iter().find(|x| x.id == p).and_then(|x| x.parent);
            }
            d
        };
        let mut keyed: Vec<(usize, Live)> = Vec::new();
        let depths: Vec<usize> = all.iter().map(depth).collect();
        for (d, l) in depths.into_iter().zip(all) {
            keyed.push((d, l));
        }
        keyed.sort_by_key(|(d, l)| (std::cmp::Reverse(*d), std::cmp::Reverse(l.id.0)));
        keyed.into_iter().map(|(_, l)| l).collect()
    }

    /// The tree in pre-order by id.
    pub(super) fn tree(&self) -> Vec<SessionRow> {
        let mut all: Vec<&Live> = self.lives().collect();
        all.sort_by_key(|l| l.id.0);
        let mut rows = Vec::new();
        let selected = self.session.as_ref().map(|l| l.id);
        let mut stack: Vec<(&Live, usize)> =
            all.iter().filter(|l| l.parent.is_none_or(|p| !all.iter().any(|x| x.id == p))).map(|l| (*l, 0)).rev().collect();
        while let Some((l, depth)) = stack.pop() {
            rows.push(SessionRow { id: l.id, depth, name: l.name.clone(), phase: l.phase, selected: Some(l.id) == selected });
            stack.extend(all.iter().filter(|c| c.parent == Some(l.id)).map(|c| (*c, depth + 1)).rev());
        }
        rows
    }

    /// The Frames tab's session line: the selected session among the tree's, or `None` for a tree of fewer than two.
    pub(crate) fn session_line(&self) -> Option<String> {
        let rows = self.tree();
        if rows.len() < 2 {
            return None;
        }
        let k = rows.iter().position(|r| r.selected)?;
        Some(format!(" Session: {} ({} of {}) ▾ ", rows[k].name, k + 1, rows.len()))
    }

    /// Stops the tree gracefully and returns what to wait for. `DapClient::shutdown` sends its own `Stop`.
    fn retire(&mut self) -> Option<JoinHandle<()>> {
        // Dropping the build kills its process group.
        self.building = None;
        self.choice = None;
        let clients: Vec<DapClient> = self.take_tree().into_iter().map(|l| l.client).collect();
        if !clients.is_empty() {
            self.retire_clients(clients);
        }
        self.retiring.take()
    }

    /// Ends `clients` in order, after what is already retiring: each `shutdown` sends its `Stop` when it is called, so a
    /// parent's goes after its child ended. The first (deepest) client's `Stop` goes out here, not after what was
    /// retiring before, so a slow earlier tree never delays it.
    fn retire_clients(&mut self, clients: Vec<DapClient>) {
        let before = self.retiring.take();
        let mut clients = clients.into_iter();
        let first = clients.next().map(DapClient::shutdown);
        self.retiring = Some(tokio::spawn(async move {
            if let Some(b) = before {
                let _ = b.await;
            }
            if let Some(f) = first {
                f.await;
            }
            for c in clients {
                c.shutdown().await;
            }
        }));
    }

    /// A build step runs, or its executables wait for a choice.
    fn pending_build(&self) -> bool {
        self.building.is_some() || self.choice.is_some()
    }

    fn new_session_id(&mut self) -> SessionId {
        self.next_id += 1;
        SessionId(self.next_id)
    }
}

/// A Debug Test at Caret start: what `prepare` debugs instead of choosing a configuration. `block` is
/// `test_block(&test)`; tests may swap its build.
struct TestStart {
    task: RunTask,
    block: DebugBlock,
    test: RustTest,
}

struct Job {
    root: PathBuf,
    debug: DebugConfig,
    tasks: Vec<RunTask>,
    blocks: BTreeMap<String, DebugBlock>,
    selected: Option<String>,
    language: Option<String>,
    file: Option<String>,
    test: Option<TestStart>,
}

/// Whether the file's text differs from what is on disk: an open buffer's dirty state; a closed file has none.
fn source_modified(editor: &Editor, path: &Path) -> bool {
    editor.index_of(path).is_some_and(|i| editor.buffers[i].dirty())
}

/// The sources in `sources` with an open buffer.
fn open_sources<T>(editor: &Editor, sources: &BTreeMap<PathBuf, T>) -> BTreeSet<PathBuf> {
    sources.keys().filter(|p| editor.index_of(p).is_some()).cloned().collect()
}

/// The marks as `setBreakpoints` entries; a disabled spec is left out, and a source left with no entry is too, since an
/// empty list is what `breakpoint_changes` sends to clear it. `gdb_wire` is gdb's two quirks. It adds a line end to every
/// log message: gdb prints one exactly as given, and the Console holds a partial line until a line end, so without one
/// the log lines would run together. And it sends a hit count N >= 1 as N-1: gdb reads `hitCondition` as the number of
/// hits to skip, while jetl's hit count means "stop from the Nth hit on". Any other text goes as typed.
fn wire_breakpoints(marks: &BTreeMap<PathBuf, Vec<(usize, BreakpointSpec)>>, gdb_wire: bool) -> BTreeMap<PathBuf, Vec<SourceBreakpoint>> {
    let hit = |h: &String| match h.trim().parse::<u64>() {
        Ok(n) if gdb_wire && n >= 1 => (n - 1).to_string(),
        _ => h.clone(),
    };
    marks
        .iter()
        .filter_map(|(path, lines)| {
            let entries: Vec<SourceBreakpoint> = lines
                .iter()
                .filter(|(_, spec)| spec.enabled)
                .map(|(line, spec)| SourceBreakpoint {
                    line: *line,
                    condition: spec.condition.clone(),
                    log_message: spec.log_message.clone().map(|m| if gdb_wire { m + "\n" } else { m }),
                    hit_condition: spec.hit_condition.as_ref().map(hit),
                })
                .collect();
            (!entries.is_empty()).then(|| (path.clone(), entries))
        })
        .collect()
}

/// What to send: the sources gone from `now` with an empty list, since `all_breakpoints` has no empty ones and an
/// empty list is what clears; those whose lines or specs changed; those that became open, because a closed file's lines hold
/// no state, so a reopened one has to be told again what the adapter thinks of them.
fn breakpoint_changes(
    sent: &BTreeMap<PathBuf, Vec<SourceBreakpoint>>,
    was_open: &BTreeSet<PathBuf>,
    now: &BTreeMap<PathBuf, Vec<SourceBreakpoint>>,
    open: &BTreeSet<PathBuf>,
) -> BTreeMap<PathBuf, Vec<SourceBreakpoint>> {
    let mut changes: BTreeMap<PathBuf, Vec<SourceBreakpoint>> =
        sent.keys().filter(|p| !now.contains_key(*p)).map(|p| (p.clone(), Vec::new())).collect();
    for (path, lines) in now {
        if sent.get(path) != Some(lines) || (open.contains(path) && !was_open.contains(path)) {
            changes.insert(path.clone(), lines.clone());
        }
    }
    changes
}

/// What one adapter says of a mark on `line`. The key is the user's line and never moves: another line goes into `adapter_line`.
fn apply_breakpoint(line: usize, v: &mut BpVerdict, bp: &Breakpoint) {
    v.state = if bp.reason.as_deref() == Some("failed") {
        BpState::Failed
    } else if bp.verified {
        BpState::Verified
    } else {
        BpState::Pending
    };
    if bp.id.is_some() {
        v.id = bp.id;
    }
    // On the wire lines are 1-based; 0 or absent says nothing about where it is.
    if let Some(l) = bp.line.filter(|l| *l > 0) {
        let adapter = (l - 1) as usize;
        v.adapter_line = (adapter != line).then_some(adapter);
    }
    v.message = bp.message.clone();
}

/// An adapter's message as one display line: each of its lines cleaned of escape sequences and control
/// characters, the non-empty ones joined by a space.
fn one_line(message: &str) -> String {
    let lines: Vec<String> = message.split(['\n', '\r']).map(|l| clean(l.as_bytes())).filter(|l| !l.is_empty()).collect();
    lines.join(" ")
}

/// The saved list after an adapter declared `declared`: declared order, first of a repeated id, no empty id, the
/// adapter's label, `on` by the rule of `chosen_filters` (a saved choice, else `default`). Saved ids it no longer declares go.
fn merge_filters(saved: &[SavedFilter], declared: &[ExceptionFilter]) -> Vec<SavedFilter> {
    let on = chosen_filters(declared, &filter_choices(saved));
    let mut seen: Vec<&str> = Vec::new();
    let mut out = Vec::new();
    for f in declared {
        if f.filter.is_empty() || seen.contains(&f.filter.as_str()) {
            continue;
        }
        seen.push(&f.filter);
        out.push(SavedFilter { filter: f.filter.clone(), label: f.label.clone(), on: on.contains(&f.filter) });
    }
    out
}

/// A saved list as `SessionSpec::exception_filters` and `Command::SetExceptionFilters` take it.
fn filter_choices(saved: &[SavedFilter]) -> BTreeMap<String, bool> {
    saved.iter().map(|f| (f.filter.clone(), f.on)).collect()
}

/// `name:line` (1-based) of a breakpoint, for its dialogs and toasts.
fn breakpoint_place(path: &Path, line: usize) -> String {
    format!("{}:{}", path.file_name().map_or_else(String::new, |n| one_line(&n.to_string_lossy())), line + 1)
}

fn breakpoint_gone(path: &Path, line: usize) -> String {
    format!("The breakpoint on {} is gone", breakpoint_place(path, line))
}

/// What View Breakpoints says of a breakpoint's verdict: `disabled` for a disabled one, open or closed file; else a
/// closed file has none, an open one the state and the line the adapter put it on. Adapter text goes through `one_line`.
fn breakpoint_verdict(entry: &BreakpointEntry) -> String {
    if !entry.mark.spec.enabled {
        return "disabled".to_string();
    }
    if !entry.open {
        return "file closed".to_string();
    }
    let mark = &entry.mark;
    let state = match (mark.state, &mark.message) {
        (BpState::Idle, _) => String::new(),
        (BpState::Pending, _) => "pending".to_string(),
        (BpState::Verified, _) => "verified".to_string(),
        (BpState::Failed, Some(m)) => format!("failed: {}", one_line(m)),
        (BpState::Failed, None) => "failed".to_string(),
    };
    match mark.adapter_line {
        Some(l) if mark.state != BpState::Failed && state.is_empty() => format!("moved to line {}", l + 1),
        Some(l) if mark.state != BpState::Failed => format!("{state}, moved to line {}", l + 1),
        _ => state,
    }
}

/// The texts of a spec as one row's detail: `if <condition> · hit count <hit> · log <message>`.
fn breakpoint_detail(spec: &BreakpointSpec) -> String {
    let parts: Vec<String> = [("if", &spec.condition), ("hit count", &spec.hit_condition), ("log", &spec.log_message)]
        .into_iter()
        .filter_map(|(word, text)| Some(format!("{word} {}", one_line(text.as_deref()?))))
        .collect();
    parts.join(" · ")
}

/// Most characters of an adapter's name, type, value or error that are looked at: a value can be megabytes.
const MAX_TEXT: usize = 1024;

/// An adapter's text for a variable row: cut to `MAX_TEXT` characters first so a huge value is not walked, then
/// one clean line; `…` ends a cut one.
fn var_text(raw: &str) -> String {
    let cut = raw.char_indices().nth(MAX_TEXT).map_or(raw, |(i, _)| &raw[..i]);
    let mut text = one_line(cut);
    if cut.len() < raw.len() {
        text.push('…');
    }
    text
}

/// What the Evaluate dialog starts with: the selection when it is short and one clean line, else the word at the caret.
fn evaluate_prefill(b: &crate::editor::buffer::Buffer) -> String {
    let r = b.view.sel().range();
    if !r.is_empty() && r.end - r.start <= 200 {
        let selected = b.selected_text();
        if !selected.chars().any(char::is_control) {
            return selected;
        }
    }
    super::lsp_nav::word_at(b, b.view.sel().head)
}

fn var_item_of_scope(s: &Scope) -> VarItem {
    VarItem { name: var_text(&s.name), reference: s.variables_reference, expensive: s.expensive, ..VarItem::default() }
}

/// A watch's value. The name stays the expression: `VarTree::set_watch` keeps it.
fn watch_item(b: &EvaluateBody) -> VarItem {
    VarItem {
        value: var_text(&b.result),
        ty: var_text(&b.ty),
        reference: b.variables_reference,
        children: b.indexed_variables.max(0).saturating_add(b.named_variables.max(0)),
        ..VarItem::default()
    }
}

fn var_item(v: &Variable) -> VarItem {
    VarItem {
        name: var_text(&v.name),
        value: var_text(&v.value),
        ty: var_text(&v.ty),
        reference: v.variables_reference,
        children: v.indexed_variables.max(0).saturating_add(v.named_variables.max(0)),
        ..VarItem::default()
    }
}

/// Whether `output` is gdb's word on a breakpoint of the start, which it says for every one because `launch` loads the
/// program only at `configurationDone`: `No source file named <path>.`, then `Breakpoint <n> (-source <path> -line <l>)
/// pending.`, which uses up that entry of `early`. Anything else is the Console's, so another wording shows as gdb wrote it.
fn early_gdb_line(output: &str, early: &mut BTreeMap<PathBuf, Vec<usize>>) -> bool {
    if early.is_empty() {
        return false;
    }
    let Some(text) = output.strip_suffix('\n') else { return false };
    let named = text.strip_prefix("\u{274c}\u{fe0f} ").unwrap_or(text);
    if let Some(path) = named.strip_prefix("No source file named ").and_then(|r| r.strip_suffix('.')) {
        return early.contains_key(Path::new(path));
    }
    let Some((number, rest)) = text.strip_prefix("Breakpoint ").and_then(|t| t.split_once(" (-source ")) else { return false };
    let Some((path, line)) = rest.strip_suffix(") pending.").and_then(|r| r.rsplit_once(" -line ")) else { return false };
    if number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let Some(line) = line.parse::<usize>().ok().and_then(|l| l.checked_sub(1)) else { return false };
    let Some(lines) = early.get_mut(Path::new(path)) else { return false };
    let Some(at) = lines.iter().position(|l| *l == line) else { return false };
    lines.remove(at);
    if lines.is_empty() {
        early.remove(Path::new(path));
    }
    true
}

/// The working directory of a launch: `cwd` from the configuration, taken from `root` when relative.
fn launch_cwd(launch: &Value, root: &Path) -> PathBuf {
    launch["cwd"].as_str().map_or_else(|| root.to_path_buf(), |c| root.join(expand_tilde(c)))
}

/// The Console line for a mark the adapter never placed: no event comes for it, so the first stop or the exit says it.
fn not_placed_line(source: &Path, line: usize) -> Option<RunLine> {
    source.file_name()?;
    let place = breakpoint_place(source, line);
    let link = Link { path: source.to_path_buf(), line, col: 0, span: 11..11 + place.len() };
    Some(RunLine {
        text: format!("Breakpoint {place} not placed: no code loaded for this line"),
        severity: Some(Severity::Warning),
        link: Some(link),
    })
}

/// The Console line for a verdict the user should read: a failed breakpoint, or one the adapter put on another
/// line. A verified breakpoint on its own line, or a pending one, says nothing. The location is the user's line.
fn verdict_line(source: &Path, line: usize, mark: &BreakpointMark) -> Option<RunLine> {
    source.file_name()?;
    let place = breakpoint_place(source, line);
    let (rest, severity, target) = if mark.state == BpState::Failed {
        let rest = match &mark.message {
            Some(m) => format!(" failed: {}", one_line(m)),
            None => " failed".to_string(),
        };
        (rest, Some(Severity::Warning), line)
    } else if mark.state == BpState::Pending {
        return None;
    } else {
        let moved = mark.adapter_line?;
        (format!(" moved to line {}", moved + 1), None, moved)
    };
    let link = Link { path: source.to_path_buf(), line: target, col: 0, span: 11..11 + place.len() };
    Some(RunLine { text: format!("Breakpoint {place}{rest}"), severity, link: Some(link) })
}

/// A frame as the panel shows it: names cleaned as a message is, the place from `frame_location`.
fn frame_row(frame: &StackFrame, root: &Path) -> FrameRow {
    let location = frame_location(frame, root);
    let place = location
        .as_ref()
        .map(|(p, line)| format!("{}:{}", one_line(&p.file_name().map(|n| n.to_string_lossy()).unwrap_or_default()), line + 1));
    let pc = frame.instruction_pointer_reference.as_deref().map(one_line).filter(|s| !s.is_empty());
    FrameRow { id: frame.id, name: one_line(&frame.name), place, location, pc }
}

/// The rows of a `disassemble` answer. `place` (`demo.c:10`) is set where the source line changes.
fn disasm_rows(instructions: &[DisassembledInstruction]) -> Vec<DisasmRow> {
    let mut previous: Option<(String, i64)> = None;
    instructions
        .iter()
        .map(|i| {
            let name = i.location.as_ref().and_then(|l| {
                l.name
                    .as_deref()
                    .filter(|n| !n.is_empty())
                    .map(one_line)
                    .or_else(|| l.path.as_deref().and_then(|p| Path::new(p).file_name()).map(|n| one_line(&n.to_string_lossy())))
            });
            let at = match (name, i.line) {
                (Some(name), Some(line)) if line > 0 && !name.is_empty() => Some((name, line)),
                _ => None,
            };
            let place = at.as_ref().filter(|a| previous.as_ref() != Some(a)).map(|(name, line)| format!("{name}:{line}"));
            previous = at;
            DisasmRow {
                address: one_line(&i.address),
                symbol: i.symbol.as_deref().map(one_line).filter(|s| !s.is_empty()),
                instruction: one_line(&i.instruction.replace('\t', " ")),
                place,
            }
        })
        .collect()
}

/// The file and 0-based line a frame is at, when it has a source file: not when `line` is 0, the source is absent
/// or has a `sourceReference` (not a file), or its path is empty. A relative path is joined to the root. The frame
/// id and column are not read, so 0 is no special value.
fn frame_location(frame: &StackFrame, root: &Path) -> Option<(PathBuf, usize)> {
    if frame.line <= 0 {
        return None;
    }
    let source = frame.source.as_ref()?;
    if source.source_reference.is_some_and(|r| r > 0) {
        return None;
    }
    let path = source.path.as_deref().filter(|p| !p.is_empty())?;
    Some((root.join(path), (frame.line - 1) as usize))
}

/// The index of the frame a stop shows: the first one, in the adapter's order, that `frame_location` places in a
/// file; 0 when none does. gdb 17.2 and 18.1 stop a C++ exception catchpoint in libstdc++ (`__cxa_throw`,
/// `__cxa_begin_catch`), which has no source, so the user's own frame below it is the one to show.
fn stop_frame(frames: &[StackFrame], root: &Path) -> usize {
    frames.iter().position(|f| frame_location(f, root).is_some()).unwrap_or(0)
}

/// Reads the project files, picks the configuration and the adapter, and resolves the launch arguments.
fn prepare(job: Job) -> Result<Prepared, String> {
    let (tasks, blocks);
    let (task, block, test) = match job.test {
        // A test start reads no configuration: a broken `.jetl/run.toml` is not its business.
        Some(TestStart { task, block, test }) => (task, block, Some(test)),
        None => {
            let (mut t, tasks_error) = load_tasks(&job.root, &job.tasks);
            let (b, blocks_error) = load_debug_blocks(&job.root, &job.blocks);
            let imported = launch_json::load(&job.root, &|k| std::env::var(k).ok());
            launch_json::append_tasks(&mut t, &imported.entries);
            (tasks, blocks) = (t, b);
            // `load_debug_blocks` is the only reporter of a bad block: Run does not show it.
            if let Some(e) = blocks_error.or(tasks_error) {
                return Err(e);
            }
            // A launch.json entry takes its block from the import alone; the `[debug.*]` tables never apply to it.
            let block_of = |t: &RunTask| -> Result<Option<DebugBlock>, String> {
                if t.origin == Origin::LaunchJson {
                    return launch_json::block_for(&imported, &t.name).transpose();
                }
                Ok(blocks.get(&t.name).cloned().or_else(|| default_block(t)))
            };
            let written = |t: &RunTask| -> Option<DebugBlock> {
                if t.origin == Origin::LaunchJson {
                    return launch_json::block_for(&imported, &t.name).and_then(Result::ok);
                }
                blocks.get(&t.name).cloned()
            };
            let (task, block) = match &job.selected {
                Some(name) => {
                    let task =
                        tasks.iter().find(|t| &t.name == name).ok_or_else(|| format!("Run configuration '{name}' no longer exists"))?;
                    let block = block_of(task)?
                        .ok_or_else(|| format!("Configuration '{name}' has no [debug.\"{name}\"] table in .jetl/run.toml"))?;
                    (task, block)
                }
                // A written block wins over a default, whatever the order of the tasks.
                None => tasks
                    .iter()
                    .find_map(|t| written(t).map(|b| (t, b)))
                    .or_else(|| tasks.iter().find_map(|t| default_block(t).map(|b| (t, b))))
                    .ok_or_else(|| "No debug configuration: add [debug.<name>] to .jetl/run.toml".to_string())?,
            };
            (task.clone(), block, None)
        }
    };
    let task = &task;
    let root = job.root.as_path();
    let adapter =
        choose_adapter(&job.debug, &block, job.language.as_deref(), &|cmd| crate::doctor::resolve(cmd, root, &crate::util::fs::which))?;
    let vars = LaunchVars { workspace_folder: root.to_string_lossy().into_owned(), file: job.file, artifact: None };
    let mut launch = resolve_launch(&adapter, &block, task, &vars, &process_env);
    let build = resolve_build(&block, task, &vars);
    if build.is_none() && needs_artifact(&launch) {
        return Err(format!("Cannot debug '{}': ${{artifact}} needs a build step: add build = [...] to its debug table", task.name));
    }
    check_line_breaks(&task.name, &launch)?;
    let request = block.request;
    let not_started = match request {
        StartRequest::Launch => NOT_STARTED.to_string(),
        StartRequest::Attach => procs::attach_failed_text(launch["pid"].as_i64(), procs::ptrace_scope(Path::new(procs::PTRACE_SCOPE))),
    };
    let pick_process = request == StartRequest::Attach && launch["pid"].as_str() == Some(PICK_PROCESS);
    if pick_process {
        if build.is_some() {
            return Err(format!("Cannot debug '{}': an attach that asks for its process cannot have a build step", task.name));
        }
        if let Some(o) = launch.as_object_mut() {
            o.remove("pid");
        }
    }
    Ok(Prepared { name: task.name.clone(), adapter, launch, build, test, request, not_started, pick_process })
}

/// The adapter Attach to Process uses.
const ATTACH_ADAPTER: &str = "gdb";

struct AttachJob {
    root: PathBuf,
    debug: DebugConfig,
    pid: u32,
}

/// Attach to Process's start: gdb, `{"pid": N}`, no configuration read.
fn prepare_attach(job: AttachJob) -> Result<Prepared, String> {
    let pid = job.pid;
    let comm = procs::comm(Path::new(procs::PROC), pid).ok_or_else(|| format!("Process {pid} has exited"))?;
    let block = DebugBlock { adapter: Some(ATTACH_ADAPTER.into()), request: StartRequest::Attach, ..DebugBlock::default() };
    let root = job.root.as_path();
    let adapter = choose_adapter(&job.debug, &block, None, &|cmd| crate::doctor::resolve(cmd, root, &crate::util::fs::which))?;
    Ok(Prepared {
        name: format!("process {pid} ({})", one_line(&comm)),
        adapter,
        launch: json!({"pid": pid}),
        build: None,
        test: None,
        request: StartRequest::Attach,
        not_started: procs::attach_failed_text(Some(i64::from(pid)), procs::ptrace_scope(Path::new(procs::PTRACE_SCOPE))),
        pick_process: false,
    })
}

/// The refusal of Debug Test at Caret for any file but Rust.
const DEBUG_TEST_RUST_ONLY: &str =
    "Debug Test at Caret supports Rust only; Python and JavaScript wait for debug adapter research (yman 451)";

/// What a session under gdb 17.2 says when `launch` left no program: it answers `launch` with success and only logs the
/// failure of `cd`, `file` and `run`. gdb 18.1 fails the `launch` instead, so this text is 17.2's; no version check is
/// made, by design (yman 496).
const NOT_STARTED: &str = "The program did not start: check launch.program and launch.cwd";

/// Whether gdb's `cd <cwd>` fails, after which it stays in the root it was spawned in and an absolute `program` runs
/// there with no sign at all. gdb expands a leading `~` itself, so that is left to it.
fn gdb_cd_fails(cwd: &str, root: &Path) -> bool {
    !cwd.starts_with('~') && !root.join(cwd).is_dir()
}

/// gdb runs `cd <cwd>` and `file <program>`, and `gdb.execute` runs each line of a string as a command.
fn check_line_breaks(name: &str, launch: &Value) -> Result<(), String> {
    for (key, what) in [("cwd", "its working directory"), ("program", "its program"), ("target", "its target")] {
        if launch[key].as_str().is_some_and(|v| v.contains(['\n', '\r'])) {
            return Err(format!("Cannot debug '{name}': line break in {what}"));
        }
    }
    Ok(())
}

/// Whether the build words ask Cargo for its JSON stream: `--message-format=json...` or `--message-format json...`.
fn asks_for_json(argv: &[String]) -> bool {
    argv.iter().any(|w| w.starts_with("--message-format=json"))
        || argv.windows(2).any(|w| w[0] == "--message-format" && w[1].starts_with("json"))
}

impl App {
    pub(super) fn perform_debug(&mut self, a: DebugAction) {
        match a {
            DebugAction::Start => self.debug_start(),
            DebugAction::Stop => self.debug_stop(),
            DebugAction::Attach => self.debug_pick_process(Box::new(|app, pid| app.debug_attach(pid))),
            DebugAction::Resume => self.debug_resume(ResumeKind::Continue),
            DebugAction::StepOver => self.debug_resume(ResumeKind::Next),
            DebugAction::StepInto => self.debug_resume(ResumeKind::StepIn),
            DebugAction::StepOut => self.debug_resume(ResumeKind::StepOut),
            DebugAction::StepOverInstruction => self.debug_resume(ResumeKind::NextInstruction),
            DebugAction::StepIntoInstruction => self.debug_resume(ResumeKind::StepInInstruction),
            DebugAction::ShowDisassembly => self.debug_show_disassembly(),
            DebugAction::Pause => self.debug_pause(),
            DebugAction::ShowExecutionPoint => self.debug_show_execution_point(),
            DebugAction::ChooseThread => self.debug_choose_thread(),
            DebugAction::SelectThread(t) => self.debug_select_thread(t),
            DebugAction::ChooseSession => self.debug_choose_session(),
            DebugAction::SelectSession(id) => self.debug_select_session(SessionId(id)),
            DebugAction::Evaluate => self.debug_evaluate_dialog(),
            DebugAction::RunToCursor => self.debug_run_to_cursor(),
            DebugAction::EditBreakpoint => self.debug_edit_breakpoint_at_caret(),
            DebugAction::ToggleBreakpointEnabled => self.debug_toggle_breakpoint_enabled_at_caret(),
            DebugAction::RemoveWatch => {
                if self.debug_panel.remove_watch(self.debug.phase()) {
                    self.dirty_frame = true;
                }
            }
            // The Console's and Frames' list keys: `perform` hands them to the panel.
            DebugAction::Up
            | DebugAction::Down
            | DebugAction::PageUp
            | DebugAction::PageDown
            | DebugAction::Home
            | DebugAction::End
            | DebugAction::Open
            | DebugAction::Expand
            | DebugAction::Collapse => {}
        }
    }

    fn debug_start(&mut self) {
        self.debug_start_with(None);
    }

    /// The head of every start: the build and the live session the press replaces are gone, `starting` is set.
    /// Returns what to wait for before the new adapter runs.
    fn debug_begin_start(&mut self) -> Option<JoinHandle<()>> {
        // The build the press replaces is gone below; a start that is refused must not leave `building` on screen.
        if self.debug.pending_build() {
            self.debug_panel.set_stage(Some(BuildStage::NotStarted));
        }
        let before = self.debug.retire();
        // The live session's `Ended` will be dropped, so its marks' states go now.
        self.editor.reset_breakpoint_states();
        self.debug_refresh_breakpoint_list();
        self.editor.set_execution_point(None);
        self.debug_panel.clear_stack();
        self.editor.set_selected_frame(None);
        self.debug.seq += 1;
        self.debug.starting = true;
        before
    }

    fn debug_start_with(&mut self, test: Option<TestStart>) {
        let before = self.debug_begin_start();
        let (seq, generation, tx) = (self.debug.seq, self.workspace.generation, self.bus_tx.clone());
        let job = Job {
            root: self.workspace.root.clone(),
            debug: self.config.debug.clone(),
            tasks: self.config.run.all(),
            blocks: self.config.run.debug.clone(),
            selected: self.run.selected.clone(),
            language: self.editor.active_buffer().and_then(|b| b.language()).map(|l| l.name.to_string()),
            file: self.editor.active_path().map(|p| p.to_string_lossy().into_owned()),
            test,
        };
        self.debug.retiring = Some(tokio::spawn(async move {
            if let Some(b) = before {
                let _ = b.await;
            }
            let result = tokio::task::spawn_blocking(move || prepare(job)).await.unwrap_or_else(|e| Err(format!("Debug: {e}")));
            let _ = tx.send(AppMsg::DebugReady { generation, seq, result: Box::new(result) });
        }));
    }

    /// Attaches gdb to `pid`, replacing a live session: the same retire-and-prepare path as `debug_start`.
    fn debug_attach(&mut self, pid: u32) {
        let before = self.debug_begin_start();
        let (seq, generation, tx) = (self.debug.seq, self.workspace.generation, self.bus_tx.clone());
        let job = AttachJob { root: self.workspace.root.clone(), debug: self.config.debug.clone(), pid };
        self.debug.retiring = Some(tokio::spawn(async move {
            if let Some(b) = before {
                let _ = b.await;
            }
            let result = tokio::task::spawn_blocking(move || prepare_attach(job)).await.unwrap_or_else(|e| Err(format!("Debug: {e}")));
            let _ = tx.send(AppMsg::DebugReady { generation, seq, result: Box::new(result) });
        }));
    }

    /// Opens Attach to Process; `then` runs once, with the chosen pid, only on Enter. It is dropped on Escape, on a
    /// newer pick, on a root switch and when another palette replaces the picker.
    pub(crate) fn debug_pick_process(&mut self, then: PidCallback) {
        self.debug.pick_seq += 1;
        let seq = self.debug.pick_seq;
        self.debug.pick = Some(Pick { seq, then });
        self.open_palette(PaletteKind::Processes);
        let (generation, tx) = (self.workspace.generation, self.bus_tx.clone());
        tokio::task::spawn_blocking(move || {
            let items = procs::list(Path::new(procs::PROC), Path::new(procs::PASSWD), std::process::id());
            let ptrace_scope = procs::ptrace_scope(Path::new(procs::PTRACE_SCOPE));
            let _ = tx.send(AppMsg::DebugProcesses { generation, seq, items, ptrace_scope });
        });
        self.dirty_frame = true;
    }

    pub(super) fn debug_cancel_pick(&mut self) {
        self.debug.pick = None;
    }

    pub(super) fn debug_processes(&mut self, generation: u64, seq: u64, items: Vec<procs::ProcInfo>, ptrace_scope: Option<u8>) {
        if generation != self.workspace.generation || self.debug.pick.as_ref().is_none_or(|p| p.seq != seq) {
            tracing::debug!("dropping the process list of an older pick");
            return;
        }
        self.debug.ptrace_scope = ptrace_scope;
        let rows: Vec<ProcessItem> =
            items.into_iter().map(|i| ProcessItem { pid: i.pid, user: one_line(&i.user), command: var_text(&i.cmdline) }).collect();
        if let Some(p) = self.palette.as_mut().filter(|p| p.kind == PaletteKind::Processes) {
            p.set_processes(rows, false);
        }
        self.dirty_frame = true;
    }

    pub(super) fn debug_process_chosen(&mut self, pid: u32) {
        if let Some(p) = self.debug.pick.take() {
            (p.then)(self, pid);
        }
    }

    /// Attaches with an already prepared start: sets `launch["pid"]`, the request and the failure text, then launches.
    pub(crate) fn debug_launch_attach(&mut self, mut p: Prepared, pid: u32) {
        if self.debug.active() || self.debug.starting() {
            return self.notify(Level::Info, "Attach cancelled: another debug session started");
        }
        if let Some(o) = p.launch.as_object_mut() {
            o.insert("pid".into(), json!(pid));
        } else {
            p.launch = json!({"pid": pid});
        }
        p.request = StartRequest::Attach;
        p.not_started = procs::attach_failed_text(Some(i64::from(pid)), self.debug.ptrace_scope);
        self.debug_launch(p, None);
    }

    /// `run.debug_test_at_caret`: debug the Rust test (or module of tests) around the caret.
    pub(super) fn debug_test_at_caret(&mut self) {
        let rust = self.editor.active_buffer().and_then(|b| b.language()).is_some_and(|l| l.name == "rust");
        // One refusal text for a buffer that is not Rust and for a result that holds no Rust test.
        let found = if rust {
            self.caret_test("Debug Test at Caret", &["rust"], DEBUG_TEST_RUST_ONLY)
                .and_then(|(task, test)| test.map(|t| (task, t)).ok_or_else(|| DEBUG_TEST_RUST_ONLY.to_string()))
        } else {
            Err(DEBUG_TEST_RUST_ONLY.to_string())
        };
        match found {
            Ok((mut task, test)) => {
                // The full path, not the module path inside the file as Run names it.
                task.name = format!("Test {}", test.filter.trim_end_matches("::"));
                if let Some(b) = self.editor.active_buffer().filter(|b| b.dirty()) {
                    let name = b.path.as_deref().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    self.notify(Level::Info, format!("Debugging the saved version of {name}"));
                }
                let block = test_block(&test);
                self.debug_start_with(Some(TestStart { task, block, test }));
            }
            Err(e) => self.notify(Level::Info, e),
        }
    }

    fn debug_stop(&mut self) {
        if self.debug.session.is_some() {
            for live in self.debug.lives_mut() {
                live.stop_requested = true;
            }
            self.debug_stop_leaves(false);
        } else if self.debug.starting {
            if self.debug.pending_build() {
                self.debug_panel.set_stage(Some(BuildStage::NotStarted));
            }
            self.debug.building = None;
            self.debug.choice = None;
            self.debug.starting = false;
            self.debug.seq += 1;
            self.notify(Level::Info, "Debug start cancelled");
        } else {
            self.notify(Level::Info, "No debug session is running");
        }
    }

    /// Sends `Stop` to every session with no child in the tree, so the tree ends deepest first: each end sends it to the
    /// new leaves (`debug_session_ended`). `only_unsent` skips the ones that have had it.
    fn debug_stop_leaves(&mut self, only_unsent: bool) {
        let parents: Vec<SessionId> = self.debug.lives().filter_map(|l| l.parent).collect();
        for live in self.debug.lives_mut() {
            if parents.contains(&live.id) || (only_unsent && live.stop_sent) {
                continue;
            }
            live.stop_sent = true;
            live.client.send(Command::Stop);
        }
    }

    pub(super) fn debug_ready(&mut self, generation: u64, seq: u64, result: Result<Prepared, String>) {
        if generation != self.workspace.generation || seq != self.debug.seq {
            tracing::debug!("dropping the start of an older debug session");
            return;
        }
        let mut p = match result {
            Ok(p) => p,
            Err(e) => {
                self.debug.starting = false;
                return self.notify(Level::Warn, e);
            }
        };
        if p.pick_process {
            // The picker is a start of its own: `debug_launch_attach` refuses while this one still counts.
            self.debug.starting = false;
            return self.debug_pick_process(Box::new(move |app, pid| app.debug_launch_attach(p, pid)));
        }
        match p.build.take() {
            Some(spec) => self.debug_begin_build(p, spec),
            None => self.debug_launch(p, None),
        }
    }

    /// The build step is a stage of the start: the session id is allocated now, so its lines are an ordinary
    /// `DebugOutput` and a newer start's id drops what an older build prints late. `starting` stays true.
    fn debug_begin_build(&mut self, p: Prepared, spec: Spec) {
        let id = self.debug.new_session_id();
        self.debug_panel.start(&p.name, id);
        self.debug_panel.set_tab(DebugTab::Console);
        self.debug_panel.set_stage(Some(BuildStage::Building));
        let words: Vec<String> = spec.argv.iter().map(|w| quote_word(w)).collect();
        self.debug_panel.push(vec![RunLine::plain(format!("$ {}", words.join(" ")))]);
        self.debug_show_window();
        self.notify(Level::Info, format!("Building {}", p.name));
        if !spec.cwd.is_dir() {
            return self.debug_build_failed(format!("Cannot build '{}': {} is not a directory", p.name, spec.cwd.display()));
        }
        let json = asks_for_json(&spec.argv);
        let task = match crate::run::process::spawn(&spec) {
            Ok(t) => t,
            Err(e) => {
                let word = spec.argv.first().map_or("", String::as_str);
                return self.debug_build_failed(format!("Cannot build '{}': cannot run {word}: {e}", p.name));
            }
        };
        let pid = Arc::new(AtomicU32::new(task.pid));
        let tags = BuildTags { generation: self.workspace.generation, seq: self.debug.seq, session: id };
        let drive = drive_build(task, spec, self.workspace.root.clone(), tags, self.bus_tx.clone(), pid.clone(), p.test.clone());
        // The prepare task that held this has finished: it sent the message being handled.
        self.debug.retiring = Some(tokio::spawn(drive));
        self.debug.building = Some(Building { _group: BuildGroup(pid), prepared: p, session: id, json });
    }

    /// The start ends here: the title, the Console and a toast say why.
    fn debug_build_failed(&mut self, text: String) {
        self.debug.starting = false;
        self.debug_panel.set_stage(Some(BuildStage::Failed));
        let mut line = RunLine::plain(text.clone());
        line.severity = Some(Severity::Error);
        self.debug_panel.push(vec![line]);
        self.notify(Level::Warn, text);
    }

    /// A start refused after its build: nothing is launched.
    fn debug_refuse(&mut self, text: String) {
        self.debug.starting = false;
        self.debug_panel.set_stage(Some(BuildStage::NotStarted));
        self.notify(Level::Warn, text);
    }

    pub(super) fn debug_built(&mut self, generation: u64, seq: u64, end: RunEnd, artifacts: Vec<Artifact>) {
        if generation != self.workspace.generation || seq != self.debug.seq {
            tracing::debug!("dropping the end of an older debug build");
            return;
        }
        let Some(Building { prepared: p, session, json, .. }) = self.debug.building.take() else { return };
        let name = &p.name;
        match end {
            RunEnd::Code(0) => {}
            RunEnd::Code(c) => return self.debug_build_failed(format!("Build of '{name}' failed with exit code {c}")),
            RunEnd::Signal(s) => return self.debug_build_failed(format!("Build of '{name}' was killed by signal {s}")),
            RunEnd::Failed(e) => return self.debug_build_failed(format!("Build of '{name}' failed: {e}")),
        }
        if !needs_artifact(&p.launch) {
            return self.debug_launch(p, Some(session));
        }
        match artifacts.len() {
            0 if p.test.is_some() => {
                let filter = p.test.as_ref().map_or("", |t| t.filter.as_str());
                self.debug_refuse(format!("Cannot debug '{name}': no test executable of its build lists {filter}"))
            }
            0 => {
                let advice = if json { "" } else { ". A Cargo build needs --message-format=json" };
                self.debug_refuse(format!("Cannot debug '{name}': its build named no executable, so ${{artifact}} has no value{advice}"))
            }
            1 => self.debug_launch_artifact(p, session, &artifacts[0]),
            _ => {
                self.debug_panel.set_stage(Some(BuildStage::Choosing));
                self.debug.choice = Some(Choice { prepared: p, session, artifacts, offered: false });
                self.debug_offer_artifacts();
            }
        }
    }

    /// Also on the tick: nothing is offered over a dialog, and the open one keeps its text.
    pub(super) fn debug_offer_artifacts(&mut self) {
        if self.dialog.is_some() {
            return;
        }
        let root = self.workspace.root.clone();
        let seq = self.debug.seq;
        let Some(c) = self.debug.choice.as_mut().filter(|c| !c.offered) else { return };
        c.offered = true;
        let items: Vec<String> = c.artifacts.iter().map(|a| a.label(&root)).collect();
        let message = format!("The build made {} executables. Which one?", items.len());
        self.dialog = Some(Dialog::choice(DialogId::DebugArtifact { seq }, "Debug", &message, items));
    }

    /// The dialog's answer: `None` is a cancel, which starts nothing and stops nothing else.
    pub(super) fn debug_artifact_chosen(&mut self, seq: u64, i: Option<usize>) {
        if seq != self.debug.seq {
            return;
        }
        let Some(c) = self.debug.choice.take() else { return };
        match i.and_then(|i| c.artifacts.get(i).cloned()) {
            Some(a) => self.debug_launch_artifact(c.prepared, c.session, &a),
            None => {
                self.debug.starting = false;
                self.debug_panel.set_stage(Some(BuildStage::NotStarted));
                self.notify(Level::Info, "Debug start cancelled");
            }
        }
    }

    fn debug_launch_artifact(&mut self, mut p: Prepared, session: SessionId, artifact: &Artifact) {
        let path = artifact.path.to_string_lossy();
        // A line break would run as a gdb command; see `check_line_breaks`.
        if path.contains(['\n', '\r']) {
            return self.debug_refuse(format!("Cannot debug '{}': line break in the path of its executable", p.name));
        }
        fill_artifact(&mut p.launch, &path);
        self.debug_launch(p, Some(session));
    }

    /// Starts the adapter. `session` is the id the build's Console already has; without a build the id and the
    /// Console are new, and a failed adapter start leaves the old Console as it was.
    fn debug_launch(&mut self, p: Prepared, session: Option<SessionId>) {
        self.debug.starting = false;
        let generation = self.workspace.generation;
        let root = self.workspace.root.clone();
        let gdb = p.adapter.name == "gdb";
        // The name alone says nothing of what `[debug.adapters.gdb] command` runs, and a very large answer ends the session.
        let trusted_paging = gdb && p.adapter.command.first().is_some_and(|c| Path::new(c).file_name().is_some_and(|f| f == "gdb"));
        let mut listen = None;
        let conn = match &mut self.debug.connector {
            // gdb is started on its stdio by its own spawn; a socket for it would be ignored and `${socket}` left as written.
            _ if gdb && p.adapter.transport == Transport::ClientAddr => {
                Err(std::io::Error::other("gdb speaks DAP over stdio only; transport = \"client-addr\" is not supported for it"))
            }
            _ if gdb && p.adapter.transport == Transport::Listen => {
                Err(std::io::Error::other("gdb speaks DAP over stdio only; transport = \"listen\" is not supported for it"))
            }
            _ if p.adapter.address.is_some() && p.adapter.transport != Transport::Listen => {
                Err(std::io::Error::other("transport = \"listen\" is the only one that takes address"))
            }
            _ if p.adapter.address.as_deref().is_some_and(|a| parse_address(a).is_none()) => {
                Err(std::io::Error::other(bad_address(p.adapter.address.as_deref().unwrap_or_default())))
            }
            // On the main loop's thread, so it lasts as long as jetl. A stopped gdb cannot see stdin close, so it would stay,
            // with its debuggee, after jetl is killed; its own death takes the debuggee. Other adapters may clean up on
            // stdin's EOF, which SIGKILL would take away, and none could be tried, so they are not tied.
            Connector::Process if gdb => {
                debug_assert_eq!(std::thread::current().name(), Some("main"), "the tie would end with this thread");
                spawn_tied_to_thread(&p.adapter.name, &p.adapter.command, &root)
            }
            Connector::Process if p.adapter.transport == Transport::ClientAddr => {
                let tx = self.bus_tx.clone();
                let wait = self.debug.connect_wait.unwrap_or(CONNECT_WAIT);
                // The id the session gets below, without spending one on a failed start.
                let id = session.unwrap_or(SessionId(self.debug.next_id + 1));
                connect_client_addr(&p.adapter, &root, wait, move |text| {
                    let _ = tx.send(AppMsg::Dap(DapMsg { generation, session: id, body: DapBody::Error(text) }));
                })
            }
            Connector::Process if p.adapter.transport == Transport::Listen => {
                let tx = self.bus_tx.clone();
                let wait = self.debug.connect_wait.unwrap_or(CONNECT_WAIT);
                let id = session.unwrap_or(SessionId(self.debug.next_id + 1));
                connect_listen(&p.adapter, &root, wait, move |text| {
                    let _ = tx.send(AppMsg::Dap(DapMsg { generation, session: id, body: DapBody::Error(text) }));
                })
                .map(|(conn, addr)| {
                    listen = Some(addr);
                    conn
                })
            }
            Connector::Process => spawn_process(&p.adapter.name, &p.adapter.command, &root),
            #[cfg(test)]
            Connector::Fake(connect) => connect(),
        };
        let conn = match conn {
            Ok(c) => c,
            Err(e) => {
                if session.is_some() {
                    self.debug_panel.set_stage(Some(BuildStage::NotStarted));
                }
                return self.notify(Level::Error, format!("Debug adapter '{}' could not start: {e}", p.adapter.name));
            }
        };
        let id = session.unwrap_or_else(|| self.debug.new_session_id());
        let sent = wire_breakpoints(&self.editor.all_breakpoints(), gdb);
        let open = open_sources(&self.editor, &sent);
        tracing::debug!("dap: breakpoints at start: {sent:?}");
        let breakpoints = sent
            .iter()
            .map(|(p, v)| (p.clone(), SourceBreakpoints { breakpoints: v.clone(), modified: source_modified(&self.editor, p) }))
            .collect();
        let early = sent.iter().map(|(p, v)| (p.clone(), v.iter().map(|b| b.line).collect())).collect();
        let cwd = launch_cwd(&p.launch, &root);
        let lost_cwd = p.launch["cwd"].as_str().filter(|c| gdb && gdb_cd_fails(c, &root)).map(one_line);
        let exception_filters = self.debug.exception_filters.get(&p.adapter.name).map(|v| filter_choices(v)).unwrap_or_default();
        let spec = SessionSpec {
            id,
            generation,
            adapter_id: p.adapter.name.clone(),
            request: p.request,
            launch: p.launch,
            breakpoints,
            exception_filters,
        };
        let output_tx = self.bus_tx.clone();
        let gate = Arc::new(ConsoleGate::new(MAX_QUEUED));
        let console = spawn_console(cwd, root.clone(), gate.clone(), move |lines| {
            let _ = output_tx.send(AppMsg::DebugOutput { generation, session: id, lines });
        });
        if session.is_none() {
            self.debug_panel.start(&p.name, id);
        } else {
            self.debug_panel.set_stage(None);
        }
        let tx = self.bus_tx.clone();
        let emit_gate = gate.clone();
        let client = DapClient::start(spec, conn, move |m| {
            forward_output(&emit_gate, m, |m| {
                let _ = tx.send(AppMsg::Dap(m));
            });
        });
        self.debug.session = Some(Live {
            id,
            adapter: p.adapter.name.clone(),
            request: p.request,
            not_started: p.not_started,
            client,
            phase: Phase::Initializing,
            exit_code: None,
            stop_requested: false,
            early,
            gdb_wire: gdb,
            told_unplaced: false,
            start_unproven: gdb,
            sent,
            open,
            epoch: 0,
            console,
            gate,
            trusted_paging,
            run_to: None,
            run_to_quiet: None,
            mem: MemWatch::default(),
            instruction_step: false,
            instruction_wanted: false,
            listen,
            parent: None,
            name: p.name.clone(),
            last_stop: None,
            stop_sent: false,
        });
        self.notify(Level::Info, format!("Debugging {} with {}", p.name, p.adapter.name));
        if let Some(c) = lost_cwd {
            self.notify(Level::Warn, format!("Working directory not found: {c}"));
        }
        self.debug_show_window();
    }

    /// The first start in this run shows the Debug window without taking focus; a later one leaves it as it is.
    fn debug_show_window(&mut self) {
        if self.debug.window_shown {
            return;
        }
        self.debug.window_shown = true;
        self.debug_reveal_window();
    }

    /// Shows the Debug window unless it is, without taking focus.
    fn debug_reveal_window(&mut self) {
        if self.layout.is_visible(ToolWindowId::Debug) {
            return;
        }
        self.layout.show(ToolWindowId::Debug);
        // `show` replaces the slot's occupant and leaves focus alone.
        if let Some(cur) = self.focus.current.tool_window()
            && !self.layout.is_visible(cur)
        {
            self.focus.set(PanelId::Editor);
        }
    }

    /// Alt+F8: the Evaluate dialog, prefilled with the selection or the word at the caret.
    fn debug_evaluate_dialog(&mut self) {
        if !self.debug.suspended() {
            return self.notify(Level::Info, "No paused debug session");
        }
        if self.dialog.is_some() {
            return;
        }
        let initial = self.editor.active_buffer().map(evaluate_prefill).unwrap_or_default();
        let dialog = Dialog::input(DialogId::DebugEvaluate, "Evaluate", "Expression, in the selected frame:", &initial, "Evaluate");
        self.dialog = Some(dialog.with_check("Add to watches", self.debug.add_watch));
        self.dispatcher.reset();
    }

    /// Alt+Shift+F8: edit the breakpoint on the caret's line.
    fn debug_edit_breakpoint_at_caret(&mut self) {
        match self.editor.breakpoint_target() {
            Err(hint) => self.notify(Level::Info, hint),
            Ok((path, line)) if self.editor.breakpoint_spec(&path, line).is_none() => {
                self.notify(Level::Info, format!("No breakpoint on line {}: Ctrl+F8 sets one", line + 1));
            }
            Ok((path, line)) => self.debug_edit_breakpoint(path, line),
        }
    }

    /// The choice dialog for the breakpoint on `line` (0-based) of `path`, open or closed file; works in any debug
    /// phase and with no session at all.
    pub(super) fn debug_edit_breakpoint(&mut self, path: PathBuf, line: usize) {
        let Some(spec) = self.editor.breakpoint_spec(&path, line) else {
            return self.notify(Level::Info, breakpoint_gone(&path, line));
        };
        if self.dialog.is_some() {
            return;
        }
        let shown = |t: &Option<String>, none: &str| t.as_deref().map_or_else(|| none.to_string(), one_line);
        let items = vec![
            format!("Condition: {}", shown(&spec.condition, "none")),
            format!("Log message: {}", shown(&spec.log_message, "none (it stops)")),
            format!("Hit count: {}", shown(&spec.hit_condition, "none (every hit)")),
        ];
        let message = breakpoint_place(&path, line);
        self.dialog = Some(Dialog::choice(DialogId::DebugBreakpoint { path, line }, "Edit Breakpoint", &message, items));
        self.dispatcher.reset();
    }

    /// The rows of View Breakpoints: every breakpoint with its texts, relative to the root.
    pub(super) fn breakpoint_items(&self) -> Vec<BreakpointItem> {
        self.editor
            .breakpoint_entries()
            .into_iter()
            .map(|e| BreakpointItem {
                place: format!("{}:{}", one_line(&display_path(&e.path, &self.workspace.root)), e.line + 1),
                detail: breakpoint_detail(&e.mark.spec),
                verdict: breakpoint_verdict(&e),
                state: e.mark.state,
                spec: e.mark.spec,
                path: e.path,
                line: e.line,
            })
            .collect()
    }

    /// Shift+Delete in View Breakpoints: the breakpoint goes and a live session is told at once.
    pub(super) fn debug_remove_breakpoint(&mut self, path: PathBuf, line: usize) {
        if !self.editor.remove_breakpoint(&path, line) {
            return self.notify(Level::Info, breakpoint_gone(&path, line));
        }
        self.debug_sync_breakpoints();
        self.debug_refresh_breakpoint_list();
        self.dirty_frame = true;
    }

    /// The rows of View Breakpoints above the breakpoints: every saved exception filter, by adapter name then declared order.
    pub(super) fn exception_filter_items(&self) -> Vec<ExceptionFilterItem> {
        self.debug
            .exception_filters
            .iter()
            .flat_map(|(adapter, list)| {
                list.iter().map(move |f| ExceptionFilterItem {
                    adapter: adapter.clone(),
                    filter: f.filter.clone(),
                    label: if f.label.is_empty() { one_line(&f.filter) } else { one_line(&f.label) },
                    on: f.on,
                })
            })
            .collect()
    }

    /// A session declared its capabilities. The root's declaration rewrites its adapter's saved exception filters, keeping
    /// the user's choices; a child's start leaves the saved list, its spec already carries the choices. The selected
    /// session's declaration sets whether disassembly is offered.
    fn debug_started(&mut self, session: SessionId, capabilities: &Capabilities) {
        if self.debug.session.as_ref().is_some_and(|l| l.id == session) {
            self.debug_panel.set_can_disassemble(capabilities.supports_disassemble_request);
        }
        if let Some(live) = self.debug.live(session)
            && live.parent.is_none()
        {
            let adapter = live.adapter.clone();
            let saved = self.debug.exception_filters.get(&adapter).map(Vec::as_slice).unwrap_or_default();
            let merged = merge_filters(saved, &capabilities.exception_breakpoint_filters);
            if merged.is_empty() {
                self.debug.exception_filters.remove(&adapter);
            } else {
                self.debug.exception_filters.insert(adapter, merged);
            }
        }
        self.debug_refresh_breakpoint_list();
    }

    /// Space or Enter on an exception filter row of View Breakpoints: the choice flips and every live session of the tree
    /// with that adapter is told the full set at once.
    pub(super) fn debug_toggle_exception_filter(&mut self, adapter: String, filter: String) {
        if let Some(list) = self.debug.exception_filters.get_mut(&adapter)
            && let Some(f) = list.iter_mut().find(|f| f.filter == filter)
        {
            f.on = !f.on;
            let choices = filter_choices(list);
            for live in self.debug.lives().filter(|l| l.adapter == adapter && l.phase != Phase::Ended) {
                live.client.send(Command::SetExceptionFilters { choices: choices.clone() });
            }
        }
        self.debug_refresh_breakpoint_list();
        self.dirty_frame = true;
    }

    /// Rebuilds the rows of an open View Breakpoints palette; nothing when none is open.
    pub(super) fn debug_refresh_breakpoint_list(&mut self) {
        if !self.palette.as_ref().is_some_and(|p| p.wants(Source::Breakpoints)) {
            return;
        }
        let items = self.breakpoint_items();
        let filters = self.exception_filter_items();
        if let Some(p) = self.palette.as_mut() {
            p.set_exception_filters(filters);
            p.set_breakpoints(items);
        }
        self.dirty_frame = true;
    }

    /// The choice's answer: the input for the condition, log message or hit count, prefilled with it.
    pub(super) fn debug_breakpoint_field(&mut self, path: PathBuf, line: usize, field: BreakpointField) {
        let Some(spec) = self.editor.breakpoint_spec(&path, line) else {
            return self.notify(Level::Info, breakpoint_gone(&path, line));
        };
        let place = breakpoint_place(&path, line);
        let (title, message, initial) = match field {
            BreakpointField::LogMessage => (
                "Log Message",
                format!("Print this at {place} instead of stopping; {{expr}} shows a value (empty: stop):"),
                spec.log_message.unwrap_or_default(),
            ),
            BreakpointField::Condition => (
                "Breakpoint Condition",
                format!("Stop at {place} only when this is true (empty: always):"),
                spec.condition.unwrap_or_default(),
            ),
            BreakpointField::HitCount => (
                "Hit Count",
                format!("Stop at {place} from this hit on; a number (empty: every hit):"),
                spec.hit_condition.unwrap_or_default(),
            ),
        };
        self.dialog = Some(Dialog::input(DialogId::DebugBreakpointText { path, line, field }, title, &message, &initial, "Set"));
        self.dispatcher.reset();
    }

    /// The input's answer: the field becomes the text (blank clears it) and the adapter is told at once.
    pub(super) fn debug_set_breakpoint_text(&mut self, path: PathBuf, line: usize, field: BreakpointField, text: &str) {
        if text.chars().any(char::is_control) {
            let what = match field {
                BreakpointField::Condition => "A condition",
                BreakpointField::LogMessage => "A log message",
                BreakpointField::HitCount => "A hit count",
            };
            return self.notify(Level::Warn, format!("{what} is one line of plain text"));
        }
        let Some(mut spec) = self.editor.breakpoint_spec(&path, line) else {
            return self.notify(Level::Info, breakpoint_gone(&path, line));
        };
        *match field {
            BreakpointField::Condition => &mut spec.condition,
            BreakpointField::LogMessage => &mut spec.log_message,
            BreakpointField::HitCount => &mut spec.hit_condition,
        } = BreakpointSpec::text(text);
        if !self.editor.set_breakpoint_spec(&path, line, spec) {
            return self.notify(Level::Info, breakpoint_gone(&path, line));
        }
        self.debug_sync_breakpoints();
        self.dirty_frame = true;
    }

    /// Run > Toggle Breakpoint Enabled: the breakpoint on the caret's line, kept or not sent.
    fn debug_toggle_breakpoint_enabled_at_caret(&mut self) {
        match self.editor.breakpoint_target() {
            Err(hint) => self.notify(Level::Info, hint),
            Ok((path, line)) if self.editor.breakpoint_spec(&path, line).is_none() => {
                self.notify(Level::Info, format!("No breakpoint on line {}: Ctrl+F8 sets one", line + 1));
            }
            Ok((path, line)) => self.debug_toggle_breakpoint_enabled(&path, line),
        }
    }

    /// Flips `enabled` of the breakpoint on `line` (0-based) of `path`, open or closed file. The mark forgets the
    /// adapter's verdict, since a disabled one is not sent, and the adapter is told of the file at once.
    pub(super) fn debug_toggle_breakpoint_enabled(&mut self, path: &Path, line: usize) {
        let Some(mut spec) = self.editor.breakpoint_spec(path, line) else {
            return self.notify(Level::Info, breakpoint_gone(path, line));
        };
        spec.enabled = !spec.enabled;
        if !self.editor.set_breakpoint_spec(path, line, spec) {
            return self.notify(Level::Info, breakpoint_gone(path, line));
        }
        if let Some(mark) = self.editor.breakpoint_marks_mut(path).and_then(|m| m.get_mut(&line)) {
            mark.forget_state();
        }
        self.debug_sync_breakpoints();
        self.debug_refresh_breakpoint_list();
        self.dirty_frame = true;
    }

    /// The Evaluate dialog's answer. Checked, the expression becomes a watch, in any phase: it is evaluated at the
    /// next pause if not at this one. Unchecked, it is evaluated once, and the answer goes to the Console and a toast.
    pub(super) fn debug_evaluate(&mut self, text: String, add: bool) {
        let expression = text.trim().to_owned();
        if expression.is_empty() {
            return;
        }
        if expression.chars().any(char::is_control) {
            return self.notify(Level::Warn, "An expression is one line of plain text");
        }
        self.debug.add_watch = add;
        if add {
            if !self.debug_panel.add_watch(&expression) {
                return self.notify(Level::Warn, format!("At most {MAX_WATCHES} watches"));
            }
            self.debug_reveal_window();
            self.debug_sync_vars();
            self.dirty_frame = true;
            return;
        }
        if !self.debug.suspended() {
            return self.notify(Level::Info, "No paused debug session");
        }
        let Some(live) = self.debug.session.as_ref() else { return };
        let epoch = live.epoch;
        let mut arguments = json!({"expression": expression});
        if let Some(frame) = self.debug_panel.selected_frame() {
            arguments["frameId"] = json!(frame.id);
        }
        arguments["context"] = json!("watch");
        let kind = TagKind::Evaluate { seq: self.debug_panel.selection_seq(), expression };
        self.debug.send(Command::Request { command: "evaluate".into(), arguments, tag: DapTag { epoch, kind } });
    }

    /// The one-shot's answer: a line in the Console and a toast. Dropped outside a pause, `not available` while stopping included.
    fn debug_evaluate_answer(&mut self, expression: String, result: Result<Value, String>) {
        if self.debug.phase() != Some(Phase::Suspended) {
            return tracing::debug!("dropping an evaluate answer outside a pause");
        }
        let expression = one_line(&expression);
        let (text, level) = match result {
            Ok(body) => {
                let b = body_of::<EvaluateBody>("evaluate", body);
                let ty = var_text(&b.ty);
                let tail = if ty.is_empty() { String::new() } else { format!("  {ty}") };
                (format!("Evaluate: {expression} = {}{tail}", var_text(&b.result)), Level::Info)
            }
            Err(e) => (format!("Evaluate: {expression}: {}", var_text(&e)), Level::Warn),
        };
        let severity = (level == Level::Warn).then_some(Severity::Warning);
        self.debug_panel.push(vec![RunLine { severity, ..RunLine::plain(text.clone()) }]);
        self.notify(level, text);
        self.dirty_frame = true;
    }

    pub(super) fn dap_msg(&mut self, m: DapMsg) {
        if m.generation != self.workspace.generation || self.debug.live(m.session).is_none() {
            if m.generation == self.workspace.generation
                && let DapBody::Output(e) = &m.body
            {
                self.debug.release_gone(m.session, e);
            }
            tracing::debug!("dropping a message of an old debug session");
            return;
        }
        if let DapBody::Ended { reason } = m.body {
            return self.debug_session_ended(m.session, reason);
        }
        if self.debug.session.as_ref().is_none_or(|l| l.id != m.session) {
            return self.dap_parked_msg(m.session, m.body);
        }
        match m.body {
            DapBody::Phase(p) => {
                let Some(l) = self.debug.session.as_mut() else { return };
                l.phase = p;
                // Under gdb, `Running` means `launch` was answered, and so `run` is queued ahead of this ask. A resume comes here too, after a stop cleared the flag.
                if p == Phase::Running && l.start_unproven {
                    let epoch = l.epoch;
                    self.debug_ask_start(epoch, false);
                }
            }
            // Not `debug_program_seen`, which is about a first stop or exit: a program that has merely started has not stopped.
            DapBody::Process(e) => {
                tracing::debug!("dap: process {:?}, pid {:?}", e.name, e.system_process_id);
                if let Some(l) = self.debug.session.as_mut() {
                    l.start_unproven = false;
                }
            }
            DapBody::Exited(c) => {
                if let Some(l) = self.debug.session.as_mut() {
                    l.exit_code = Some(c);
                }
                self.debug_program_seen();
            }
            DapBody::Error(e) => self.notify(Level::Error, e),
            DapBody::Info(e) => self.notify(Level::Info, e),
            DapBody::Warning(e) => self.notify(Level::Warn, e),
            DapBody::Stopped { epoch, event } => self.debug_stopped(epoch, event, true),
            DapBody::Running { epoch } => self.debug_running(epoch),
            DapBody::Response { tag, result } => self.debug_response(tag, result),
            DapBody::StartDebugging { request, configuration } => self.debug_start_child(m.session, request, configuration),
            DapBody::Ended { .. } => {}
            DapBody::Breakpoints { source, requested, result } => self.debug_breakpoints_answered(m.session, &source, &requested, &result),
            DapBody::BreakpointChanged(e) => self.debug_breakpoint_changed(m.session, &e),
            // Split and matched on the Console thread: a program can print 100 000 lines a second.
            DapBody::Output(e) => {
                if let Some(l) = self.debug.session.as_mut() {
                    if e.category.as_deref() == Some("stdout") && early_gdb_line(&e.output, &mut l.early) {
                        tracing::info!("dap: not shown, said before the program loads: {}", e.output.trim_end());
                        l.gate.release(&e);
                    } else if e.category.as_deref() == Some("stdout")
                        && l.run_to_quiet.as_ref().is_some_and(|q| run_to_gdb_line(&e.output, q))
                    {
                        tracing::info!("dap: not shown, about Run to Cursor's breakpoint: {}", e.output.trim_end());
                        l.gate.release(&e);
                    } else {
                        let _ = l.console.send(e);
                    }
                }
            }
            DapBody::Started { capabilities } => self.debug_started(m.session, &capabilities),
        }
    }

    /// A message of a session of the tree that is not the selected one. A stop selects its session.
    fn dap_parked_msg(&mut self, id: SessionId, body: DapBody) {
        match body {
            DapBody::Stopped { epoch, event } => {
                if self.debug_swap_in(id) {
                    self.debug_stopped(epoch, event, true);
                }
            }
            DapBody::Phase(p) => {
                if let Some(l) = self.debug.live_mut(id) {
                    l.phase = p;
                }
            }
            DapBody::Running { epoch } => {
                if let Some(l) = self.debug.live_mut(id) {
                    l.epoch = epoch;
                    l.last_stop = None;
                }
            }
            DapBody::Exited(c) => {
                if let Some(l) = self.debug.live_mut(id) {
                    l.exit_code = Some(c);
                }
            }
            DapBody::Output(e) => {
                if let Some(l) = self.debug.live(id) {
                    let _ = l.console.send(e);
                }
            }
            DapBody::Error(e) => self.notify(Level::Error, e),
            DapBody::Info(e) => self.notify(Level::Info, e),
            DapBody::Warning(e) => self.notify(Level::Warn, e),
            DapBody::Started { capabilities } => self.debug_started(id, &capabilities),
            DapBody::BreakpointChanged(e) => self.debug_breakpoint_changed(id, &e),
            DapBody::Breakpoints { source, requested, result } => {
                self.debug_apply_breakpoints_answer(id, &source, &requested, &result, false);
                self.debug_refresh_breakpoint_list();
            }
            DapBody::StartDebugging { request, configuration } => self.debug_start_child(id, request, configuration),
            DapBody::Ended { .. } => {}
            other @ (DapBody::Response { .. } | DapBody::Process(_)) => {
                tracing::debug!("dropping a message of a parked debug session: {other:?}");
            }
        }
    }

    /// A batch from the Console thread. Judged by the panel's session, not by `Live`: the thread flushes what it
    /// holds after the session ended.
    pub(super) fn debug_output(&mut self, generation: u64, session: SessionId, lines: Vec<RunLine>) {
        if generation != self.workspace.generation || self.debug_panel.session() != Some(session) {
            tracing::debug!("dropping the output of an old debug session");
            return;
        }
        self.debug_panel.push(lines);
    }

    /// From `on_tick`: starts a read of the adapter's `VmRSS` when the live session's `MemWatch` asks and the adapter has
    /// a pid. The read runs off the main thread and comes back as `AppMsg::DebugAdapterMemory`.
    pub(super) fn debug_adapter_memory(&mut self, now: Instant) {
        let (generation, tx) = (self.workspace.generation, self.bus_tx.clone());
        let Some(live) = self.debug.session.as_mut() else { return };
        let Some(pid) = live.client.pid() else { return };
        if !live.mem.ask(now) {
            return;
        }
        let session = live.id;
        drop(tokio::task::spawn_blocking(move || {
            let kb = std::fs::read_to_string(format!("/proc/{pid}/status")).ok().as_deref().and_then(vm_rss_kb);
            let _ = tx.send(AppMsg::DebugAdapterMemory { generation, session, kb });
        }));
    }

    /// The read's answer: dropped unless `generation` and `session` are the live ones; at most one Warn per session.
    pub(super) fn debug_adapter_memory_read(&mut self, generation: u64, session: SessionId, kb: Option<u64>) {
        let stale = generation != self.workspace.generation;
        let Some(live) = self.debug.live_mut(session).filter(|_| !stale) else {
            tracing::debug!("dropping the memory reading of an old debug session");
            return;
        };
        if let Some(bytes) = live.mem.answered(kb) {
            self.notify(
                Level::Warn,
                format!(
                    "Debug adapter memory is at {:.1} GiB and grows while the program prints this fast. Stopping the session frees it.",
                    bytes as f64 / (1u64 << 30) as f64
                ),
            );
        }
    }

    /// Whether the Debug window is on screen. Another maximized window covers it and the editor.
    fn debug_window_shown(&self) -> bool {
        self.layout.is_visible(ToolWindowId::Debug) && self.layout.maximized_window().is_none_or(|tw| tw == ToolWindowId::Debug)
    }

    /// The program has run: gdb has no more to say of the start's breakpoints, and its `stdout` category is also the
    /// debuggee's, so the gate on those lines closes at the first stop or the exit.
    /// gdb sends no event for a breakpoint it cannot place, so the marks still `Pending` are told here, once per session
    /// and not after a user's Stop. A session tree tells none: a mark pending in one process may be placed by one that
    /// starts later (yman 500).
    fn debug_program_seen(&mut self) {
        let Some(live) = self.debug.session.as_mut() else { return };
        live.early.clear();
        live.start_unproven = false;
        if live.told_unplaced || live.stop_requested {
            return;
        }
        live.told_unplaced = true;
        let sources: Vec<PathBuf> = live.sent.keys().cloned().collect();
        let mut lines = Vec::new();
        for source in &sources {
            let Some(marks) = self.editor.breakpoint_marks_mut(source) else { continue };
            lines.extend(marks.iter().filter(|(_, m)| m.state == BpState::Pending).filter_map(|(l, _)| not_placed_line(source, *l)));
        }
        if !lines.is_empty() {
            self.debug_panel.push(lines);
        }
    }

    /// A stop: asks for the stack of the stopped thread, or for the threads when the event names none. `toast` is false
    /// when a stop already told is shown again.
    fn debug_stopped(&mut self, epoch: u64, event: StoppedEvent, toast: bool) {
        // The asked instruction step is over; a later `continued` (say, from the console) is not one.
        if let Some(live) = self.debug.session.as_mut() {
            live.instruction_wanted = false;
        }
        self.debug_program_seen();
        self.debug_run_to_done();
        // The earlier stop's or choice's read is over, even if this stop has no file to show.
        self.debug.view = None;
        self.debug_panel.set_reason(Some(event.reason.clone()));
        // A shown window has the reason in its title; otherwise nothing says the program stopped. A stop does not move
        // focus, so a covering window stays.
        if toast && !self.debug_window_shown() {
            self.notify(Level::Info, format!("Paused ({})", event.reason));
        }
        self.debug_panel.stop_began(event.thread_id);
        self.editor.set_selected_frame(None);
        let Some(live) = self.debug.session.as_mut() else { return };
        live.epoch = epoch;
        live.last_stop = Some(event.clone());
        // The stack first: the selector's list is the lesser answer. With no thread, the `threads` answer asks the stack.
        if let Some(t) = event.thread_id {
            self.debug_ask_stack(epoch, t);
        }
        self.debug_ask_threads(epoch);
    }

    fn debug_ask_threads(&mut self, epoch: u64) {
        let tag = DapTag { epoch, kind: TagKind::Threads };
        self.debug.send(Command::Request { command: "threads".into(), arguments: json!({}), tag });
    }

    fn debug_ask_start(&mut self, epoch: u64, confirm: bool) {
        let tag = DapTag { epoch, kind: TagKind::StartCheck { confirm } };
        self.debug.send(Command::Request { command: "threads".into(), arguments: json!({}), tag });
    }

    /// gdb 17.2's `launch` answers success whatever `cd`, `file` and `run` did, and then says nothing, so a missing program
    /// shows only as no threads. One empty answer is not enough: gdb holds an event back while a request is in flight,
    /// so a good program's `process` can land just after it (10 to 28 percent of short programs, measured). It sends
    /// them before it handles the next request, and `threads` queues behind `run`, so a second empty answer with no sign
    /// of the program is the verdict, however slow the start. The flag is the proof: any sign has cleared it.
    /// gdb 18.1 answers such a `launch` with `success: false`, so the session ends before `Running` and this check is never
    /// asked (`gdb_18_answers_a_bad_launch_with_an_error_and_no_start_toast`).
    fn debug_start_answer(&mut self, epoch: u64, confirm: bool, result: Result<Value, String>) {
        let Some(live) = self.debug.session.as_mut() else { return };
        if !live.start_unproven {
            return;
        }
        let empty = match result {
            Ok(body) => body_of::<ThreadsBody>("threads", body).threads.is_empty(),
            Err(e) => {
                tracing::debug!("dap: the start check failed: {e}");
                false
            }
        };
        if !empty || live.stop_requested || live.phase != Phase::Running {
            live.start_unproven = false;
            return;
        }
        if !confirm {
            tracing::debug!("dap: no threads and no process yet, asking once more");
            return self.debug_ask_start(epoch, true);
        }
        live.start_unproven = false;
        tracing::debug!("dap: the program did not start");
        let text = live.not_started.clone();
        self.notify(Level::Warn, text);
    }

    fn debug_ask_stack(&mut self, epoch: u64, thread: i64) {
        let tag = DapTag { epoch, kind: TagKind::StackTrace { thread } };
        let arguments = json!({"threadId": thread, "startFrame": 0, "levels": 20});
        self.debug.send(Command::Request { command: "stackTrace".into(), arguments, tag });
    }

    fn debug_running(&mut self, epoch: u64) {
        if let Some(live) = self.debug.session.as_mut() {
            live.epoch = epoch;
            live.instruction_step = live.instruction_wanted;
            live.last_stop = None;
        }
        self.debug_clear_views(true);
    }

    /// The Frames, Variables and Disassembly views show no stop: a resume, or another session's turn. A resume keeps
    /// the thread for steps and Pause.
    fn debug_clear_views(&mut self, resumed: bool) {
        self.debug.view = None;
        self.debug_panel.set_reason(None);
        self.editor.set_execution_point(None);
        if resumed {
            self.debug_panel.resumed();
        } else {
            self.debug_panel.clear_stack();
        }
        self.editor.set_selected_frame(None);
        self.debug.inline_extra = InlineExtra::default();
        self.debug_sync_inline_values();
    }

    /// Makes the parked session `id` the selected one and shows its stop again, if it is suspended. No-op for an unknown or
    /// the selected id.
    pub(super) fn debug_select_session(&mut self, id: SessionId) {
        if !self.debug_swap_in(id) {
            return;
        }
        self.debug_show_selected();
    }

    /// Shows the selected session's stop again, if it is suspended.
    fn debug_show_selected(&mut self) {
        let shown =
            self.debug.session.as_ref().filter(|l| l.phase == Phase::Suspended).and_then(|l| l.last_stop.clone().map(|e| (l.epoch, e)));
        if let Some((epoch, event)) = shown {
            self.debug_stopped(epoch, event, false);
        }
    }

    /// Swaps the selected session with the parked `id` and resets the views; `false` when there is no such parked session.
    fn debug_swap_in(&mut self, id: SessionId) -> bool {
        let Some(i) = self.debug.parked.iter().position(|l| l.id == id) else { return false };
        // A carrier not yet answered would be answered on a parked session, which has no Run to Cursor: take it away now.
        if self.debug.session.as_ref().and_then(|l| l.run_to.as_ref()).is_some_and(|r| !r.answered) {
            self.debug_run_to_done();
        }
        match self.debug.session.as_mut() {
            Some(selected) => std::mem::swap(selected, &mut self.debug.parked[i]),
            // The selected one just ended.
            None => self.debug.session = Some(self.debug.parked.remove(i)),
        }
        self.debug.parked.sort_by_key(|l| l.id.0);
        self.debug_clear_views(false);
        true
    }

    /// `parent` asked for a child session: dials it and adds it to the tree, selected unless the selected one is suspended.
    fn debug_start_child(&mut self, parent: SessionId, request: StartRequest, configuration: Value) {
        let generation = self.workspace.generation;
        if self.debug.root().is_some_and(|r| r.stop_requested) {
            return tracing::info!("dap: no child session while the tree is stopping");
        }
        let Some(p) = self.debug.live(parent) else { return };
        let (adapter, not_started, gdb_wire, trusted_paging) = (p.adapter.clone(), p.not_started.clone(), p.gdb_wire, p.trusted_paging);
        let (console, gate, listen) = (p.console.clone(), p.gate.clone(), p.listen.clone());
        let Some(addr) = child_address(&configuration, listen.as_ref()) else {
            return self.notify(
                Level::Error,
                format!("Debug adapter '{adapter}' asked for a child session, but jetl does not reach it over a socket"),
            );
        };
        let id = self.debug.new_session_id();
        let wait = self.debug.connect_wait.unwrap_or(CONNECT_WAIT);
        let tx = self.bus_tx.clone();
        let conn: std::io::Result<Conn> = match &mut self.debug.connector {
            Connector::Process => {
                let (address, rx) = tokio::sync::oneshot::channel();
                let _ = address.send(addr);
                let name = adapter.clone();
                Ok(dial_conn(rx, None, wait, ListenAddr::default(), move |t| {
                    let body = DapBody::Error(format!("Debug adapter '{name}' {t}"));
                    let _ = tx.send(AppMsg::Dap(DapMsg { generation, session: id, body }));
                }))
            }
            #[cfg(test)]
            Connector::Fake(connect) => connect(),
        };
        let conn = match conn {
            Ok(c) => c,
            Err(e) => {
                return self.notify(Level::Error, format!("Debug adapter '{adapter}' could not start a child session: {e}"));
            }
        };
        let sent = wire_breakpoints(&self.editor.all_breakpoints(), gdb_wire);
        let open = open_sources(&self.editor, &sent);
        let breakpoints = sent
            .iter()
            .map(|(p, v)| (p.clone(), SourceBreakpoints { breakpoints: v.clone(), modified: source_modified(&self.editor, p) }))
            .collect();
        let exception_filters = self.debug.exception_filters.get(&adapter).map(|v| filter_choices(v)).unwrap_or_default();
        let name = configuration["name"].as_str().map(one_line).filter(|n| !n.is_empty()).unwrap_or_else(|| format!("Session {}", id.0));
        let spec =
            SessionSpec { id, generation, adapter_id: adapter.clone(), request, launch: configuration, breakpoints, exception_filters };
        let tx = self.bus_tx.clone();
        let emit_gate = gate.clone();
        let client = DapClient::start(spec, conn, move |m| {
            forward_output(&emit_gate, m, |m| {
                let _ = tx.send(AppMsg::Dap(m));
            });
        });
        if let Some(r) = self.debug.root().map(|r| r.id).and_then(|id| self.debug.live_mut(id)) {
            r.told_unplaced = true;
        }
        self.debug.parked.push(Live {
            id,
            adapter,
            request,
            not_started,
            client,
            phase: Phase::Initializing,
            exit_code: None,
            stop_requested: false,
            early: BTreeMap::new(),
            gdb_wire,
            told_unplaced: true,
            start_unproven: false,
            sent,
            open,
            epoch: 0,
            console,
            gate,
            trusted_paging,
            run_to: None,
            run_to_quiet: None,
            mem: MemWatch::default(),
            instruction_step: false,
            instruction_wanted: false,
            listen,
            parent: Some(parent),
            name,
            last_stop: None,
            stop_sent: false,
        });
        if !self.debug.suspended() {
            self.debug_select_session(id);
        }
    }

    /// An answer to `threads` or `stackTrace`. No epoch check here: the machine drops an answer older than its
    /// epoch (rule 7). `Stop` does not bump the epoch, so a frame answer is applied only while `Suspended`. One already
    /// on the bus when a step is sent is applied too, and the step's `Running` then clears the point.
    ///
    /// There are two stack answers. The stop's (`StackTrace`) always sets the execution point at the stop frame (`stop_frame`), and opens the file and
    /// fills the list only if the user has not chosen since the stop (`DebugPanel::stop_stands`). A chosen thread's (`Frames`)
    /// fills the list and shows row 0, and is dropped unless it carries the panel's current selection seq.
    fn debug_response(&mut self, tag: DapTag, result: Result<Value, String>) {
        let phase = self.debug.phase();
        // Only the newest choice's answer counts, an error included. The tree of the variables goes with the seq,
        // and gdb reuses reference numbers, so a stale answer could fill the new tree with another variable's data.
        if let TagKind::Frames { seq, .. }
        | TagKind::Scopes { seq }
        | TagKind::Variables { seq, .. }
        | TagKind::Watch { seq, .. }
        | TagKind::InlineThis { seq, .. }
        | TagKind::InlineEval { seq, .. }
        | TagKind::Evaluate { seq, .. }
        | TagKind::Disassemble { seq } = tag.kind
            && seq != self.debug_panel.selection_seq()
        {
            tracing::debug!("dropping the answer of an older choice");
            return;
        }
        if let TagKind::StartCheck { confirm } = tag.kind {
            return self.debug_start_answer(tag.epoch, confirm, result);
        }
        if let TagKind::InlineThis { seq, children } = tag.kind {
            return self.debug_inline_this_answer(tag.epoch, seq, children, result);
        }
        if let TagKind::InlineEval { expression, .. } = tag.kind {
            return self.debug_inline_eval_answer(expression, result);
        }
        if let TagKind::Evaluate { expression, .. } = tag.kind {
            return self.debug_evaluate_answer(expression, result);
        }
        if matches!(tag.kind, TagKind::Disassemble { .. }) {
            return self.debug_disasm_answer(result);
        }
        if matches!(tag.kind, TagKind::Scopes { .. } | TagKind::Variables { .. } | TagKind::Watch { .. }) {
            return self.debug_vars_answer(tag.kind, result);
        }
        let known = self.debug.session.is_some() && self.debug_panel.thread().is_some();
        let body = match result {
            Ok(b) => b,
            Err(e) => {
                // Shutdown answers what is still outstanding with `not available`.
                if matches!(phase, Some(Phase::Stopping | Phase::Ended)) {
                    return;
                }
                let what = match tag.kind {
                    // Only the selector's list is missing: the stopped thread still shows.
                    TagKind::Threads if known => return tracing::debug!("dap: threads failed: {e}"),
                    TagKind::Threads => {
                        // No thread to ask a stack of: the Frames tab has nothing more to wait for.
                        self.debug_panel.stack_unavailable();
                        "threads"
                    }
                    TagKind::StackTrace { thread } => {
                        if self.debug_stop_stands() {
                            self.debug_panel.show_stack(thread, Vec::new());
                        }
                        "stack"
                    }
                    TagKind::Frames { thread, .. } => {
                        self.debug_panel.show_stack(thread, Vec::new());
                        "stack"
                    }
                    // handled above
                    TagKind::Scopes { .. }
                    | TagKind::Variables { .. }
                    | TagKind::Watch { .. }
                    | TagKind::InlineThis { .. }
                    | TagKind::InlineEval { .. }
                    | TagKind::Evaluate { .. }
                    | TagKind::Disassemble { .. }
                    | TagKind::StartCheck { .. } => return,
                };
                return self.notify(Level::Warn, format!("Could not read the {what}: {e}"));
            }
        };
        match tag.kind {
            TagKind::Threads => {
                let threads = body_of::<ThreadsBody>("threads", body).threads;
                tracing::debug!("dap: threads {threads:?}");
                let Some(first) = threads.first().map(|t| t.id) else {
                    if !known {
                        self.debug_panel.stack_unavailable();
                        self.notify(Level::Warn, "The adapter reports no threads");
                    }
                    return;
                };
                // Each resume or pause bumps the epoch, so a `Threads` answer that gets here while `Running`
                // can only come from `debug_pause`: no flag and no tag kind of its own is needed.
                match phase {
                    Some(Phase::Suspended) => {
                        let list = threads.into_iter().map(|t| Thread { id: t.id, name: one_line(&t.name) }).collect();
                        self.debug_panel.set_threads(list);
                        if !known {
                            self.debug_panel.set_thread(first);
                            self.debug_ask_stack(tag.epoch, first);
                        }
                    }
                    Some(Phase::Running) => {
                        self.debug_panel.set_thread(first);
                        self.debug.send(Command::Pause { thread: first });
                    }
                    _ => {}
                }
            }
            TagKind::StackTrace { thread } => {
                // `Stop` does not bump the epoch, so an answer can still arrive while `Stopping`.
                if phase != Some(Phase::Suspended) {
                    return;
                }
                let stands = self.debug_stop_stands();
                let frames = body_of::<StackTraceBody>("stackTrace", body).stack_frames;
                let root = self.workspace.root.clone();
                // After an instruction step the top frame stays, source or not: the pc is where the program is.
                let at = if self.debug.session.as_ref().is_some_and(|l| l.instruction_step) { 0 } else { stop_frame(&frames, &root) };
                match frames.get(at) {
                    Some(frame) => self.debug_show_frame(frame, stands),
                    None => {
                        self.editor.set_execution_point(None);
                        self.notify(Level::Warn, "Paused, the adapter reports no stack");
                    }
                }
                if stands {
                    self.debug_panel.show_stack(thread, frames.iter().map(|f| frame_row(f, &root)).collect());
                    self.debug_panel.select_stop_frame(at);
                }
            }
            TagKind::Frames { thread, .. } => {
                if phase != Some(Phase::Suspended) {
                    return;
                }
                let frames = body_of::<StackTraceBody>("stackTrace", body).stack_frames;
                let root = self.workspace.root.clone();
                self.debug_panel.show_stack(thread, frames.iter().map(|f| frame_row(f, &root)).collect());
                match self.debug_panel.frame(0).cloned() {
                    Some(row) => self.debug_show_row(&row, false),
                    None => self.editor.set_selected_frame(None),
                }
            }
            // handled above
            TagKind::Scopes { .. }
            | TagKind::Variables { .. }
            | TagKind::Watch { .. }
            | TagKind::InlineThis { .. }
            | TagKind::InlineEval { .. }
            | TagKind::Evaluate { .. }
            | TagKind::Disassemble { .. }
            | TagKind::StartCheck { .. } => {}
        }
    }

    /// An answer to `scopes` or `variables`, already known to carry the current seq. Failures stay on their row or
    /// in the tab; they never raise a toast: gdb answers an old reference with `list index out of range`.
    fn debug_vars_answer(&mut self, kind: TagKind, result: Result<Value, String>) {
        // `Stop` bumps neither the epoch nor the seq, so an answer can still arrive while `Stopping`.
        if self.debug.phase() != Some(Phase::Suspended) {
            return tracing::debug!("dropping a variables answer outside a pause");
        }
        match (kind, result) {
            (TagKind::Scopes { .. }, Ok(body)) => {
                let scopes = body_of::<ScopesBody>("scopes", body).scopes;
                let open = scopes_to_open(&scopes);
                self.debug_panel.show_scopes(scopes.iter().map(var_item_of_scope).collect(), &open);
                if self.config.debug.inline_values {
                    self.debug_panel.fetch_auto_scopes();
                }
                self.debug_sync_vars();
            }
            (TagKind::Scopes { .. }, Err(e)) => {
                tracing::debug!("dap: scopes failed: {e}");
                self.debug_panel.scopes_failed(var_text(&e));
            }
            (TagKind::Variables { node, .. }, Ok(body)) => {
                let variables = body_of::<VariablesBody>("variables", body).variables;
                self.debug_panel.show_children(node, variables.iter().map(var_item).collect());
                // A reopened level asks the next without waiting for the tick.
                self.debug_sync_vars();
            }
            (TagKind::Variables { node, .. }, Err(e)) => {
                tracing::debug!("dap: variables failed: {e}");
                self.debug_panel.children_failed(node, var_text(&e));
            }
            (TagKind::Watch { node, .. }, Ok(body)) => {
                let b = body_of::<EvaluateBody>("evaluate", body);
                self.debug_panel.show_watch(node, Ok(watch_item(&b)));
                // A reopened watch asks its children without waiting for the tick.
                self.debug_sync_vars();
            }
            // A watch that cannot be evaluated says so on its row: it is no news, and at another stop it may work.
            (TagKind::Watch { node, .. }, Err(e)) => {
                tracing::debug!("dap: evaluate failed: {e}");
                self.debug_panel.show_watch(node, Err(var_text(&e)));
            }
            _ => {}
        }
        self.dirty_frame = true;
    }

    /// Puts the selected frame's variables at the line ends of its file while paused, or clears them. Cheap when
    /// nothing they are built from changed (the tick calls it).
    pub(super) fn debug_sync_inline_values(&mut self) {
        let target = (self.config.debug.inline_values && self.debug.suspended())
            .then(|| self.debug_panel.selected_frame().and_then(|f| f.location.clone()))
            .flatten()
            .and_then(|(path, line)| {
                let i = self.editor.index_of(&path)?;
                let b = &self.editor.buffers[i];
                Some((
                    InlineKey {
                        seq: self.debug_panel.selection_seq(),
                        loaded: self.debug_panel.auto_loaded(),
                        buffer: b.id,
                        version: b.version(),
                        line,
                        extra: self.debug.inline_extra.revision,
                    },
                    i,
                ))
            });
        if target.map(|t| t.0) == self.debug.inline {
            return;
        }
        for b in &mut self.editor.buffers {
            if !b.inline_values.is_empty() {
                b.inline_values.clear();
            }
        }
        if let Some((key, i)) = target {
            let top = self.debug_panel.top_values();
            let mut values: Vec<(&str, &str, bool)> = top.iter().map(|v| (v.name.as_str(), v.value.as_str(), v.shadowed)).collect();
            // After the frame variables: a local or an argument of the same name wins, as in C++.
            let extra = &self.debug.inline_extra;
            if let (Members::Loaded(members), true) = (&extra.members, extra.seq == key.seq) {
                values.extend(members.iter().map(|(n, v)| (n.as_str(), v.as_str(), false)));
            }
            if extra.seq == key.seq {
                values.extend(extra.evals.iter().filter_map(|(e, v)| Some((e.as_str(), v.as_deref()?, false))));
            }
            self.editor.buffers[i].set_frame_values(key.line, &values);
        }
        self.debug.inline = target.map(|t| t.0);
        self.dirty_frame = true;
    }

    /// On the tick, and after the scopes arrive: asks what the Variables tab wants and has not asked. Nothing is
    /// asked while the tab is not on screen, so a user who never opens it pays no round trip per step. With
    /// `[debug] inline_values` on, the scopes and the variables of the auto scopes are asked while it is hidden too.
    pub(super) fn debug_sync_vars(&mut self) {
        self.debug_sync_inline_values();
        if !self.debug.suspended() {
            return;
        }
        let shown = self.debug_window_shown();
        let inline = self.config.debug.inline_values && self.debug_panel.selected_frame().is_some_and(|f| f.location.is_some());
        let Some(live) = self.debug.session.as_ref() else { return };
        let (epoch, trusted) = (live.epoch, live.trusted_paging);
        let mut moved = false;
        if (shown || inline)
            && let Some((frame, seq)) = self.debug_panel.scopes_wanted_for(inline)
        {
            let tag = DapTag { epoch, kind: TagKind::Scopes { seq } };
            self.debug.send(Command::Request { command: "scopes".into(), arguments: json!({"frameId": frame}), tag });
            moved = true;
        }
        let seq = self.debug_panel.selection_seq();
        if shown {
            for ask in self.debug_panel.take_watch_asks() {
                let arguments = json!({"expression": ask.expression, "frameId": ask.frame, "context": "watch"});
                let tag = DapTag { epoch, kind: TagKind::Watch { node: ask.node, seq } };
                self.debug.send(Command::Request { command: "evaluate".into(), arguments, tag });
                moved = true;
            }
        }
        for ask in self.debug_panel.take_var_asks() {
            moved = true;
            if !trusted && ask.children > UNPAGED_LIMIT {
                self.debug_panel.children_failed(ask.node, format!("too many elements ({})", ask.children));
                continue;
            }
            let mut arguments = json!({"variablesReference": ask.reference});
            if ask.children > MAX_CHILDREN as i64 {
                arguments["start"] = json!(ask.start);
                arguments["count"] = json!(MAX_CHILDREN);
            }
            let tag = DapTag { epoch, kind: TagKind::Variables { node: ask.node, seq } };
            self.debug.send(Command::Request { command: "variables".into(), arguments, tag });
        }
        if self.config.debug.inline_values {
            moved |= self.debug_ask_inline_this(epoch, seq);
        }
        if moved {
            self.dirty_frame = true;
        }
    }

    /// In a C or C++ frame, asks `*this` once per selection seq (its members are the bare names the frame variables
    /// lack) and the one-level member expressions written above the stop, up to `INLINE_EVAL_CAP`. Whether
    /// anything was sent.
    fn debug_ask_inline_this(&mut self, epoch: u64, seq: u64) -> bool {
        let Some(frame) = self.debug_panel.selected_frame() else { return false };
        let Some((path, line)) = frame.location.clone() else { return false };
        let frame_id = frame.id;
        let Some(i) = self.editor.index_of(&path) else { return false };
        if !self.editor.buffers[i].language().is_some_and(|l| matches!(l.name, "c" | "cpp")) {
            return false;
        }
        let mut sent = false;
        if matches!(self.debug.inline_extra_for(seq).members, Members::Unasked)
            && self.debug_panel.top_values().iter().any(|v| v.name == "this")
        {
            self.debug.inline_extra_for(seq).members = Members::Asked;
            let arguments = json!({"expression": "*this", "frameId": frame_id, "context": "hover"});
            let tag = DapTag { epoch, kind: TagKind::InlineThis { seq, children: false } };
            self.debug.send(Command::Request { command: "evaluate".into(), arguments, tag });
            sent = true;
        }
        let key = (self.editor.buffers[i].id, self.editor.buffers[i].version(), line);
        if self.debug.inline_extra_for(seq).expr_key != Some(key) {
            let found = self.editor.buffers[i].frame_member_exprs(line);
            let extra = self.debug.inline_extra_for(seq);
            extra.expr_key = Some(key);
            for e in found {
                if !extra.evals.iter().any(|(x, _)| *x == e) {
                    extra.evals.push((e, None));
                }
            }
        }
        let extra = self.debug.inline_extra_for(seq);
        let upto = extra.evals.len().min(INLINE_EVAL_CAP);
        let asks: Vec<String> = extra.evals[extra.sent.min(upto)..upto].iter().map(|(e, _)| e.clone()).collect();
        extra.sent = upto.max(extra.sent);
        for expression in asks {
            let arguments = json!({"expression": expression, "frameId": frame_id, "context": "hover"});
            let tag = DapTag { epoch, kind: TagKind::InlineEval { seq, expression } };
            self.debug.send(Command::Request { command: "evaluate".into(), arguments, tag });
            sent = true;
        }
        sent
    }

    /// A member expression's hover answer, already known to carry the current seq. Never the Console, never a
    /// toast: a failure leaves the expression out.
    fn debug_inline_eval_answer(&mut self, expression: String, result: Result<Value, String>) {
        if self.debug.phase() != Some(Phase::Suspended) {
            return tracing::debug!("dropping an inline answer outside a pause");
        }
        let shown = match result {
            Ok(body) => {
                let b = body_of::<EvaluateBody>("evaluate", body);
                shown_value(&b.result, b.variables_reference)
            }
            Err(e) => {
                tracing::debug!("dap: inline `{expression}` failed: {e}");
                None
            }
        };
        let extra = &mut self.debug.inline_extra;
        if let Some(slot) = extra.evals.iter_mut().find(|(e, _)| *e == expression) {
            slot.1 = shown;
        }
        extra.revision += 1;
        self.debug_sync_inline_values();
    }

    /// The `*this` evaluate, then its members. Failures only leave the members out: no toast.
    fn debug_inline_this_answer(&mut self, epoch: u64, seq: u64, children: bool, result: Result<Value, String>) {
        if self.debug.phase() != Some(Phase::Suspended) {
            return tracing::debug!("dropping an inline answer outside a pause");
        }
        let members = match (result, children) {
            (Err(e), _) => {
                tracing::debug!("dap: inline `*this` failed: {e}");
                Members::Failed
            }
            (Ok(body), false) => {
                let b = body_of::<EvaluateBody>("evaluate", body);
                if b.variables_reference > 0 {
                    let arguments = json!({"variablesReference": b.variables_reference});
                    let tag = DapTag { epoch, kind: TagKind::InlineThis { seq, children: true } };
                    self.debug.send(Command::Request { command: "variables".into(), arguments, tag });
                    Members::Asked
                } else {
                    Members::Failed
                }
            }
            (Ok(body), true) => {
                let variables = body_of::<VariablesBody>("variables", body).variables;
                let members = variables
                    .iter()
                    .filter(|v| !v.name.contains(" #"))
                    .filter_map(|v| Some((v.name.clone(), shown_value(&v.value, v.variables_reference)?)))
                    .collect();
                Members::Loaded(members)
            }
        };
        let extra = self.debug.inline_extra_for(seq);
        extra.members = members;
        extra.revision += 1;
        self.debug_sync_inline_values();
    }

    /// Asks for the selected frame's instructions while the Disassembly tab shows during a pause, once per selection seq.
    pub(super) fn debug_sync_disasm(&mut self) {
        if !self.debug.suspended() || !self.debug_window_shown() {
            return;
        }
        let Some(epoch) = self.debug.session.as_ref().map(|l| l.epoch) else { return };
        if let Some((reference, seq)) = self.debug_panel.disasm_wanted() {
            let arguments =
                json!({"memoryReference": reference, "instructionOffset": 0, "instructionCount": DISASM_COUNT, "resolveSymbols": true});
            let tag = DapTag { epoch, kind: TagKind::Disassemble { seq } };
            self.debug.send(Command::Request { command: "disassemble".into(), arguments, tag });
            self.dirty_frame = true;
        }
    }

    /// An answer to `disassemble`, already known to carry the current seq. A failure stays in the tab and never
    /// raises a toast.
    fn debug_disasm_answer(&mut self, result: Result<Value, String>) {
        // `Stop` bumps neither the epoch nor the seq, so an answer can still arrive while `Stopping`.
        if self.debug.phase() != Some(Phase::Suspended) {
            return tracing::debug!("dropping a disassembly answer outside a pause");
        }
        match result {
            Ok(body) => {
                let rows = disasm_rows(&body_of::<DisassembleBody>("disassemble", body).instructions);
                self.debug_panel.show_disasm(rows);
            }
            Err(e) => {
                tracing::debug!("dap: disassemble failed: {e}");
                self.debug_panel.disasm_failed(var_text(&e));
            }
        }
        self.dirty_frame = true;
    }

    /// Run > Show Disassembly: the Debug window, focused, on its Disassembly tab.
    fn debug_show_disassembly(&mut self) {
        if !self.layout.is_visible(ToolWindowId::Debug) {
            self.layout.show(ToolWindowId::Debug);
        }
        self.focus.set(PanelId::Debug);
        self.debug_panel.set_tab(DebugTab::Disassembly);
    }

    /// No frame or thread was chosen since the stop began, so the stop's own answer may fill the list and open the file.
    fn debug_stop_stands(&self) -> bool {
        self.debug.session.is_some() && self.debug_panel.stop_stands()
    }

    /// Sets the execution point from the frame, and opens its file without taking focus when `open`.
    fn debug_show_frame(&mut self, frame: &StackFrame, open: bool) {
        match frame_location(frame, &self.workspace.root) {
            Some((path, line)) => {
                tracing::debug!("dap: execution point {}:{line}", path.display());
                self.editor.set_execution_point(Some(ExecutionPoint { path: path.clone(), line }));
                if open {
                    self.debug_open_view(path, line, false);
                }
            }
            None => {
                self.editor.set_execution_point(None);
                if open && !(self.debug_window_shown() && self.debug_panel.tab() == DebugTab::Disassembly) {
                    self.notify(Level::Info, format!("Paused in {}, no source", one_line(&frame.name)));
                }
            }
        }
    }

    /// A frame was chosen in the list, by key or mouse. Frame ids and rows hold only while paused.
    pub(super) fn debug_choose_frame(&mut self, index: usize, focus: bool) {
        if !self.debug.suspended() {
            return;
        }
        let Some(row) = self.debug_panel.frame(index).cloned() else { return };
        self.debug_show_row(&row, focus);
    }

    /// Shows a frame in the editor. The line is marked unless it is where the arrow is. A frame with no file moves nothing.
    fn debug_show_row(&mut self, row: &FrameRow, focus: bool) {
        let Some((path, line)) = row.location.clone() else {
            self.debug.view = None;
            self.editor.set_selected_frame(None);
            return self.debug_sync_inline_values();
        };
        let here = ExecutionPoint { path: path.clone(), line };
        let marked = self.editor.execution_point() != Some(&here);
        self.editor.set_selected_frame(marked.then_some(here));
        self.debug_open_view(path, line, focus);
        self.debug_sync_inline_values();
    }

    /// Shows a place for a stop, a frame choice or Alt+F10. Any read still in flight for an earlier one is over.
    fn debug_open_view(&mut self, path: PathBuf, line: usize, focus: bool) {
        self.debug.view = None;
        if self.editor.merge_active() {
            return self.notify(Level::Info, crate::editor::merge::BUSY);
        }
        if self.editor.index_of(&path).is_some() {
            self.open_file(path, focus);
            self.goto_target(GotoTarget::Char { line, col: 0 });
        } else {
            self.debug.next_view += 1;
            let ticket = self.debug.next_view;
            self.debug.view = Some((ticket, line));
            self.read_file(path, focus, Some(ticket));
        }
    }

    /// A read `debug_open_view` started. Unless it is the newest goal and the program is still paused, it is dropped whole,
    /// a failure included: no tab, no goto, no focus, no toast.
    pub(super) fn debug_file_loaded(
        &mut self,
        ticket: u64,
        path: PathBuf,
        mtime: Option<std::time::SystemTime>,
        result: std::io::Result<Vec<u8>>,
        focus: bool,
    ) {
        let goal = self.debug.view.filter(|(t, _)| *t == ticket && self.debug.suspended());
        let Some((_, line)) = goal else {
            return tracing::debug!("dropping the late read of {}", path.display());
        };
        self.debug.view = None;
        self.file_loaded(path, mtime, result, focus, Some(GotoTarget::Char { line, col: 0 }));
        self.debug_sync_inline_values();
    }

    fn debug_choose_thread(&mut self) {
        if !self.debug.suspended() {
            return self.notify(Level::Info, "No paused debug session");
        }
        if !self.debug_window_shown() {
            return self.notify(Level::Info, "The Debug window is not shown");
        }
        self.debug_panel.set_tab(DebugTab::Frames);
        let current = self.debug_panel.thread();
        let items: Vec<MenuItem> = self
            .debug_panel
            .threads()
            .iter()
            .map(|t| {
                let label = if t.name.is_empty() { format!("Thread {}", t.id) } else { format!("Thread {}: {}", t.id, t.name) };
                MenuItem::new(label, Action::Debug(DebugAction::SelectThread(t.id))).enabled(Some(t.id) != current)
            })
            .collect();
        if items.is_empty() {
            return self.notify(Level::Info, "No threads to choose from");
        }
        let (x, y) = self.debug_panel.menu_anchor();
        self.apply_effects(vec![Effect::ContextMenu(ContextMenu::new(items, x, y).shifted())]);
    }

    /// A menu row. The menu can outlive the stop it was opened in, so the thread has to be in the list still.
    fn debug_select_thread(&mut self, thread: i64) {
        let known = self.debug_panel.threads().iter().any(|t| t.id == thread);
        if !self.debug.suspended() || !known || self.debug_panel.thread() == Some(thread) {
            return;
        }
        let Some(epoch) = self.debug.session.as_ref().map(|l| l.epoch) else { return };
        let seq = self.debug_panel.select_thread(thread);
        self.editor.set_selected_frame(None);
        self.debug.view = None;
        let tag = DapTag { epoch, kind: TagKind::Frames { thread, seq } };
        let arguments = json!({"threadId": thread, "startFrame": 0, "levels": 20});
        self.debug.send(Command::Request { command: "stackTrace".into(), arguments, tag });
    }

    /// `s`: the menu of the session tree; a row selects that session.
    fn debug_choose_session(&mut self) {
        let rows = self.debug.tree();
        match rows.len() {
            0 => return self.notify(Level::Info, "No debug session"),
            1 => return self.notify(Level::Info, "Only one debug session"),
            _ => {}
        }
        if !self.debug_window_shown() {
            return self.notify(Level::Info, "The Debug window is not shown");
        }
        self.debug_panel.set_tab(DebugTab::Frames);
        let items: Vec<MenuItem> = rows
            .into_iter()
            .map(|row| {
                let paused = if row.phase == Phase::Suspended { "  paused" } else { "" };
                let label = format!("{}{}{paused}", "  ".repeat(row.depth), row.name);
                MenuItem::new(label, Action::Debug(DebugAction::SelectSession(row.id.0))).enabled(!row.selected)
            })
            .collect();
        let (x, y) = self.debug_panel.session_anchor();
        self.apply_effects(vec![Effect::ContextMenu(ContextMenu::new(items, x, y).shifted())]);
    }

    fn debug_resume(&mut self, kind: ResumeKind) {
        if !self.debug.suspended() {
            return self.notify(Level::Info, "No paused debug session");
        }
        let Some(live) = self.debug.session.as_ref() else { return };
        let Some(thread) = self.debug_panel.thread() else {
            // The stop's `threads` may have failed or come back empty: ask again, so the next key can work.
            let epoch = live.epoch;
            self.debug_ask_threads(epoch);
            return self.notify(Level::Info, "The paused thread is not known yet");
        };
        // A breakpoint cleared since the last tick has to reach the adapter before the program runs.
        self.debug_sync_breakpoints();
        if let Some(live) = self.debug.session.as_mut() {
            live.instruction_wanted = kind.instruction();
        }
        self.debug.send(Command::Resume { kind, thread });
    }

    /// Alt+F9, only while paused: a plain entry on the caret's line is added to that source's `setBreakpoints`, kept in
    /// `Live::run_to` and never in `Live::sent`. The program is not resumed here: the answer decides, so a line the adapter
    /// refuses runs nothing (see `debug_run_to_answered`). The next stop takes the entry away (`debug_run_to_done`).
    fn debug_run_to_cursor(&mut self) {
        if !self.debug.suspended() {
            return self.notify(Level::Info, "No paused debug session");
        }
        let (source, line) = match self.editor.breakpoint_target() {
            Ok(target) => target,
            Err(hint) => return self.notify(Level::Info, hint),
        };
        let Some(live) = self.debug.session.as_ref() else { return };
        if self.debug_panel.thread().is_none() {
            // As `debug_resume` does: the stop's `threads` may have failed, so ask again.
            let epoch = live.epoch;
            self.debug_ask_threads(epoch);
            return self.notify(Level::Info, "The paused thread is not known yet");
        }
        // `sent` must say what the adapter holds for the marks before the temporary entry is put on top of it.
        self.debug_sync_breakpoints();
        let Some(live) = self.debug.session.as_mut() else { return };
        let old = live.run_to.take().map(|r| r.source).filter(|s| *s != source);
        live.run_to = Some(RunTo { source: source.clone(), line, epoch: live.epoch, answered: false });
        live.run_to_quiet = None;
        let breakpoints = with_run_to(live.sent.get(&source).cloned().unwrap_or_default(), line);
        if let Some(old) = old {
            self.debug_run_to_restore(&old);
        }
        let modified = source_modified(&self.editor, &source);
        tracing::debug!("dap: run to cursor at {}:{line}", source.display());
        self.debug.send(Command::SetBreakpoints { source, breakpoints, modified });
    }

    /// The carrier's part of an answer for `source`: its line when that position is the carrier's, which the mark loop
    /// skips, since a mark never takes its verdict. The first answer decides: a refusal is a toast and an immediate
    /// restore with the program left paused; a placement resumes, but only from the pause it was asked in.
    fn debug_run_to_answered(&mut self, source: &Path, requested: &[usize], result: &[Breakpoint]) -> Option<usize> {
        let run = self.debug.session.as_ref()?.run_to.as_ref().filter(|r| r.source == source)?;
        let at = requested.iter().position(|l| *l == run.line)?;
        let (line, epoch, answered) = (run.line, run.epoch, run.answered);
        let Some(bp) = result.get(at).filter(|_| !answered) else { return Some(line) };
        // gdb speaks of a breakpoint it made, not of one it kept: a mark's id is a kept one.
        let fresh = bp.id.filter(|id| self.editor.breakpoint_marks_mut(source).is_none_or(|m| m.values().all(|mark| mark.id != Some(*id))));
        let live = self.debug.session.as_mut()?;
        if let Some(id) = fresh {
            live.run_to_quiet = Some(RunToQuiet { id, source: source.to_path_buf(), line });
        }
        let place = breakpoint_place(source, line);
        let failed = bp.reason.as_deref() == Some("failed");
        if failed || !bp.verified {
            live.run_to = None;
            let text = if failed {
                match bp.message.as_deref().map(one_line).filter(|m| !m.is_empty()) {
                    Some(m) => format!("Run to Cursor: {place} failed: {m}"),
                    None => format!("Run to Cursor: {place} failed"),
                }
            } else {
                format!("Run to Cursor: {place} not placed: no code loaded for this line")
            };
            self.notify(Level::Warn, text);
            self.debug_run_to_restore(source);
            return Some(line);
        }
        if let Some(r) = live.run_to.as_mut() {
            r.answered = true;
        }
        let resume = live.epoch == epoch;
        if let Some(l) = bp.line.filter(|l| *l > 0).filter(|l| (*l - 1) as usize != line) {
            self.notify(Level::Info, format!("Run to Cursor: no code on {place}, running to line {l}"));
        }
        if resume && self.debug.suspended() {
            self.debug_resume(ResumeKind::Continue);
        }
        Some(line)
    }

    /// Sends the marks' entries of `source` alone: the temporary entry is gone.
    fn debug_run_to_restore(&mut self, source: &Path) {
        let Some(live) = self.debug.session.as_ref() else { return };
        let breakpoints = live.sent.get(source).cloned().unwrap_or_default();
        let modified = source_modified(&self.editor, source);
        tracing::debug!("dap: run to cursor over, restoring {}", source.display());
        self.debug.send(Command::SetBreakpoints { source: source.to_path_buf(), breakpoints, modified });
    }

    /// At a stop, whatever its reason: takes the carrier and restores its source; closes the quiet window.
    fn debug_run_to_done(&mut self) {
        let Some(live) = self.debug.session.as_mut() else { return };
        live.run_to_quiet = None;
        if let Some(run) = live.run_to.take() {
            self.debug_run_to_restore(&run.source);
        }
    }

    fn debug_pause(&mut self) {
        if self.debug.phase() != Some(Phase::Running) {
            return self.notify(Level::Info, "No running debug session");
        }
        let Some(live) = self.debug.session.as_mut() else { return };
        live.instruction_step = false;
        match self.debug_panel.thread() {
            Some(thread) => self.debug.send(Command::Pause { thread }),
            None => {
                let epoch = live.epoch;
                self.debug_ask_threads(epoch);
            }
        }
    }

    fn debug_show_execution_point(&mut self) {
        let Some(p) = self.editor.execution_point().cloned() else {
            return self.notify(Level::Info, "No execution point");
        };
        self.editor.set_selected_frame(None);
        self.debug_panel.select_point_row(&p.path, p.line);
        self.debug_open_view(p.path, p.line, true);
    }

    /// An answer to the newest `setBreakpoints` of a source; results are positional. A closed file has no marks to
    /// update, and a mark gone since the request is not brought back.
    fn debug_breakpoints_answered(&mut self, session: SessionId, source: &Path, requested: &[usize], result: &[Breakpoint]) {
        self.debug_apply_breakpoints_answer(session, source, requested, result, true);
        self.debug_refresh_breakpoint_list();
    }

    /// An answer replaces the verdict of `session` on each mark, not the mark: the mark shows the merge.
    /// `selected`: the answer is the selected session's, the only one Run to Cursor's entry can ride on.
    fn debug_apply_breakpoints_answer(
        &mut self,
        session: SessionId,
        source: &Path,
        requested: &[usize],
        result: &[Breakpoint],
        selected: bool,
    ) {
        tracing::debug!("dap: breakpoints of {}: {requested:?} answered {result:?}", source.display());
        let skip = if selected { self.debug_run_to_answered(source, requested, result) } else { None };
        let Some(marks) = self.editor.breakpoint_marks_mut(source) else { return };
        // An edit moved the marks since the request: positions no longer match, and the next tick asks again.
        let sent = requested.iter().filter(|l| Some(**l) != skip);
        let enabled = marks.iter().filter(|(_, m)| m.spec.enabled).map(|(l, _)| l).filter(|l| Some(**l) != skip);
        if !sent.eq(enabled) {
            tracing::debug!(
                "dap {}: breakpoints of {} answered for {requested:?}, the marks moved since; dropped",
                session.0,
                source.display()
            );
            return;
        }
        let mut lines = Vec::new();
        for (line, bp) in requested.iter().zip(result) {
            if Some(*line) == skip {
                continue;
            }
            if let Some(mark) = marks.get_mut(line) {
                let before = (mark.state, mark.adapter_line, mark.message.clone());
                let mut verdict = BpVerdict::default();
                apply_breakpoint(*line, &mut verdict, bp);
                mark.set_verdict(session.0, verdict);
                tracing::debug!(
                    "dap {}: mark {}:{line} is {:?}, adapter line {:?}",
                    session.0,
                    source.display(),
                    mark.state,
                    mark.adapter_line
                );
                if before != (mark.state, mark.adapter_line, mark.message.clone()) {
                    lines.extend(verdict_line(source, *line, mark));
                }
            }
        }
        if !lines.is_empty() {
            self.debug_panel.push(lines);
        }
    }

    fn debug_breakpoint_changed(&mut self, session: SessionId, e: &BreakpointEvent) {
        tracing::debug!("dap: breakpoint {}: {:?}", e.reason, e.breakpoint);
        let Some(id) = e.breakpoint.id else { return };
        let mut lines = Vec::new();
        for (source, line, mark) in self.editor.breakpoint_marks_by_id_mut(session.0, id) {
            let before = (mark.state, mark.adapter_line, mark.message.clone());
            if e.reason == "removed" {
                // gdb's `removed` carries the old descriptor, so `verified` says nothing here.
                let message = Some("removed by the debug adapter".into());
                mark.set_verdict(session.0, BpVerdict { state: BpState::Failed, message, ..Default::default() });
            } else {
                let mut verdict = mark.verdict(session.0).cloned().unwrap_or_default();
                apply_breakpoint(line, &mut verdict, &e.breakpoint);
                mark.set_verdict(session.0, verdict);
            }
            tracing::debug!(
                "dap {}: mark with id {id} on line {line} is {:?}, adapter line {:?}",
                session.0,
                mark.state,
                mark.adapter_line
            );
            if before != (mark.state, mark.adapter_line, mark.message.clone()) {
                lines.extend(verdict_line(source, line, mark));
            }
        }
        if !lines.is_empty() {
            self.debug_panel.push(lines);
        }
        self.debug_refresh_breakpoint_list();
    }

    /// On the tick: tells the adapter of each source that changed since the last time. The machine holds a change that
    /// comes before its configuration in the snapshot.
    pub(super) fn debug_sync_breakpoints(&mut self) {
        if !self.debug.active() {
            return;
        }
        let Some(gdb_wire) = self.debug.root().map(|l| l.gdb_wire) else { return };
        let now = wire_breakpoints(&self.editor.all_breakpoints(), gdb_wire);
        let open = open_sources(&self.editor, &now);
        let selected = self.debug.session.as_ref().map(|l| l.id);
        // Every live session of the tree, each against what it was last told.
        for live in self.debug.lives_mut().filter(|l| l.phase != Phase::Ended) {
            let changes = breakpoint_changes(&live.sent, &live.open, &now, &open);
            live.sent = now.clone();
            live.open = open.clone();
            // The temporary entry of Run to Cursor rides on every change of its source, and `sent` stays the marks'.
            let run_to = live.run_to.as_ref().filter(|_| Some(live.id) == selected).map(|r| (r.source.clone(), r.line));
            for (source, breakpoints) in changes {
                let breakpoints = match &run_to {
                    Some((path, line)) if *path == source => with_run_to(breakpoints, *line),
                    _ => breakpoints,
                };
                let modified = source_modified(&self.editor, &source);
                let lines: Vec<usize> = breakpoints.iter().map(|b| b.line).collect();
                tracing::debug!("dap: sending breakpoints of {}: {lines:?}, modified {modified}", source.display());
                if breakpoints.iter().any(|b| b.condition.is_some() || b.log_message.is_some() || b.hit_condition.is_some()) {
                    tracing::debug!("dap: specs of {}: {breakpoints:?}", source.display());
                }
                live.client.send(Command::SetBreakpoints { source, breakpoints, modified });
            }
        }
    }

    /// `Ended` of the session `id`. The root's ends the whole tree; another one's removes it and what it started.
    fn debug_session_ended(&mut self, id: SessionId, reason: String) {
        let Some(live) = self.debug.live(id) else { return };
        if live.parent.is_none() {
            return self.debug_ended(reason);
        }
        let mut removed = self.debug.take_subtree(id);
        let ended = removed.pop().expect("the ended session is in what was removed");
        if self.debug.session.is_none() {
            // The selected one went: its nearest ancestor still in the tree is selected.
            let mut at = ended.parent;
            while let Some(p) = at {
                if self.debug_swap_in(p) {
                    self.debug_show_selected();
                    break;
                }
                at = self.debug.live(p).and_then(|l| l.parent);
            }
        }
        if !reason.is_empty() {
            self.notify(Level::Warn, format!("Debug session '{}' ended: {reason}", ended.name));
        }
        for l in removed.iter().chain([&ended]) {
            self.editor.drop_breakpoint_verdicts(l.id.0);
        }
        self.debug_refresh_breakpoint_list();
        let clients: Vec<DapClient> = removed.into_iter().chain([ended]).map(|l| l.client).collect();
        self.debug.retire_clients(clients);
        if self.debug.root().is_some_and(|r| r.stop_requested) {
            self.debug_stop_leaves(true);
        }
    }

    fn debug_ended(&mut self, reason: String) {
        let mut tree = self.debug.take_tree();
        let Some(live) = tree.pop() else { return };
        // The root's end ends the tree: what it started is stopped, deepest first.
        let clients: Vec<DapClient> = tree.into_iter().map(|l| l.client).collect();
        if !clients.is_empty() {
            self.debug.retire_clients(clients);
        }
        self.editor.reset_breakpoint_states();
        self.debug_refresh_breakpoint_list();
        self.editor.set_execution_point(None);
        self.debug_panel.clear_stack();
        self.editor.set_selected_frame(None);
        let (level, text) = match (live.stop_requested, reason.is_empty(), live.exit_code) {
            (_, false, Some(c)) => (Level::Warn, format!("Debug session ended: {reason} (exit code {c})")),
            (_, false, None) => (Level::Warn, format!("Debug session ended: {reason}")),
            (true, true, _) if live.request == StartRequest::Attach => {
                (Level::Info, "Debug session stopped; the process was detached".to_string())
            }
            (true, true, _) => (Level::Info, "Debug session stopped".to_string()),
            (false, true, Some(0)) => (Level::Info, "Debug session ended, exit code 0".to_string()),
            (false, true, Some(c)) => (Level::Warn, format!("Debug session ended, exit code {c}")),
            (false, true, None) => (Level::Info, "Debug session ended".to_string()),
        };
        self.notify(level, text);
        self.debug_sync_inline_values();
    }

    /// A root switch: the session belongs to the old root. Called before the generation changes.
    pub(crate) fn debug_root_changed(&mut self) {
        if self.dialog.as_ref().is_some_and(|d| {
            matches!(d.id, DialogId::DebugArtifact { .. } | DialogId::DebugBreakpoint { .. } | DialogId::DebugBreakpointText { .. })
        }) {
            self.dialog = None;
        }
        self.debug.retiring = self.debug.retire();
        self.debug_panel.clear();
        self.editor.reset_breakpoint_states();
        self.editor.set_execution_point(None);
        self.editor.set_selected_frame(None);
        self.debug.starting = false;
        self.debug.seq += 1;
        self.debug.pick = None;
        self.debug_sync_inline_values();
    }

    /// For `App::shutdown`: ends the session and whatever is still stopping, within a bound.
    // `use<>`: edition 2024 would otherwise capture `&mut self`, and `App::shutdown` joins this with `self.lsp`.
    pub(super) fn debug_finish(&mut self) -> impl Future<Output = ()> + Send + use<> {
        let before = self.debug.retire();
        self.debug.starting = false;
        self.debug.seq += 1;
        async move {
            if let Some(b) = before {
                // What this abandons: the adapter and its process group are killed with the runtime (the driver's `Group` kills on drop).
                // A debuggee in a group of its own goes only if the adapter's death takes it; see ARCHITECTURE.
                let _ = tokio::time::timeout(SHUTDOWN_LIMIT + Duration::from_secs(1), b).await;
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use serde_json::json;
    use tokio::sync::mpsc::UnboundedReceiver;

    use super::*;
    use crate::actions::{Action, RunAction};
    use crate::app::tests::{handle_next, load, test_app};
    use crate::dap::client::DialAddr;
    use crate::dap::config::AdapterOverride;
    use crate::dap::fake::{self, FakeAdapter, Order};
    use crate::dap::session::STOP_STAGE;
    use crate::editor::undo::TxKind;
    use crate::ui::focus::PanelId;

    pub(crate) const DEMO: &str = "[[configs]]\nname = \"demo\"\ncommand = [\"./demo\"]\n\n[debug.demo]\nadapter = \"fake\"\nlaunch = { program = \"${workspaceFolder}/demo\" }\n";

    pub(crate) fn caps() -> Value {
        json!({
            "supportsConfigurationDoneRequest": true, "supportsTerminateRequest": true, "supportTerminateDebuggee": true,
            "supportsConditionalBreakpoints": true, "supportsLogPoints": true, "supportsHitConditionalBreakpoints": true,
        })
    }

    pub(crate) fn with_fake_adapters(app: &mut App, caps: Value, order: Order) -> UnboundedReceiver<FakeAdapter> {
        // The existing fixtures pin the lazy ask (no `scopes` while hidden); the inline tests turn the key on.
        app.config.debug.inline_values = false;
        app.config.debug.adapters.insert(
            "fake".into(),
            AdapterOverride {
                command: Some(vec!["sh".into()]),
                languages: Some(vec!["c".into(), "rust".into()]),
                launch: None,
                transport: None,
                address: None,
            },
        );
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        app.debug.connector = Connector::Fake(Box::new(move || {
            let (conn, fake) = fake::connect(caps.clone(), order);
            let _ = tx.send(fake);
            Ok(conn)
        }));
        rx
    }

    /// Handles debug messages until `done`.
    pub(crate) async fn dap_until(app: &mut App, done: impl Fn(&App) -> bool) {
        while !done(app) {
            handle_next(app, |m| matches!(m, AppMsg::Dap(_) | AppMsg::DebugReady { .. } | AppMsg::DebugBuilt { .. })).await;
        }
    }

    /// Waits for `f` at most 10 s; panics `"{what} within 10 s"` so a hang fails the test.
    pub(crate) async fn within<T>(what: &str, f: impl Future<Output = T>) -> T {
        tokio::time::timeout(Duration::from_secs(10), f).await.unwrap_or_else(|_| panic!("{what} within 10 s"))
    }

    /// Like `dap_until`, and the Console thread's batches are handled too.
    pub(crate) async fn console_until(app: &mut App, done: impl Fn(&App) -> bool) {
        while !done(app) {
            handle_next(app, |m| {
                matches!(m, AppMsg::Dap(_) | AppMsg::DebugReady { .. } | AppMsg::DebugBuilt { .. } | AppMsg::DebugOutput { .. })
            })
            .await;
        }
    }

    pub(crate) fn write_run_toml(app: &App, text: &str) {
        let dir = app.workspace.root.join(".jetl");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("run.toml"), text).unwrap();
    }

    /// The session is over and reported: `Phase(Ended)` makes `active()` false one message before `Ended` removes the `Live`.
    fn gone(app: &App) -> bool {
        app.debug.session.is_none()
    }

    fn shift_f9(app: &mut App) {
        app.handle_key(KeyEvent::new(KeyCode::F(9), KeyModifiers::SHIFT));
    }

    fn ctrl_f2(app: &mut App) {
        app.handle_key(KeyEvent::new(KeyCode::F(2), KeyModifiers::CONTROL));
    }

    fn texts(app: &App) -> Vec<String> {
        app.notifications.iter().map(|n| n.text.clone()).collect()
    }

    fn last(app: &App) -> (Level, String) {
        let n = app.notifications.last().unwrap();
        (n.level, n.text.clone())
    }

    fn inject(app: &mut App, body: DapBody) {
        let (generation, session) = (app.workspace.generation, app.debug.session.as_ref().unwrap().id);
        app.dap_msg(DapMsg { generation, session, body });
    }

    /// Presses Debug and handles the start; the adapter the session talks to.
    async fn start(app: &mut App, fakes: &mut UnboundedReceiver<FakeAdapter>) -> FakeAdapter {
        shift_f9(app);
        dap_until(app, |a| a.debug.session.is_some()).await;
        fakes.try_recv().expect("an adapter was connected")
    }

    /// A fresh app with `DEMO` and a live session, past its `launch`.
    async fn live(name: &str, order: Order) -> (App, PathBuf, UnboundedReceiver<FakeAdapter>, FakeAdapter) {
        let (mut app, dir) = test_app(name);
        let mut fakes = with_fake_adapters(&mut app, caps(), order);
        write_run_toml(&app, DEMO);
        let fake = start(&mut app, &mut fakes).await;
        dap_until(&mut app, |a| a.debug.phase().is_some_and(|p| p != Phase::Initializing)).await;
        (app, dir, fakes, fake)
    }

    /// The adapter answers a stop: `terminate` ends with `terminated`, `disconnect` with its response.
    async fn cooperate(fake: &mut FakeAdapter) {
        fake.recv("terminate").await;
        fake.event("terminated", Value::Null);
        let disconnect = fake.recv("disconnect").await;
        fake.respond(&disconnect, Value::Null);
    }

    /// `debug.start` with the files as they are; the toast it ends with, no adapter connected.
    async fn refused(name: &str, toml: &str, setup: impl FnOnce(&mut App)) -> (Level, String) {
        let (mut app, dir) = test_app(name);
        let mut fakes = with_fake_adapters(&mut app, caps(), Order::LaunchDeferred);
        write_run_toml(&app, toml);
        setup(&mut app);
        shift_f9(&mut app);
        dap_until(&mut app, |a| !a.debug.starting()).await;
        assert!(fakes.try_recv().is_err(), "{name}: an adapter was connected");
        assert!(!app.debug.active(), "{name}: a session is live");
        let out = last(&app);
        let _ = std::fs::remove_dir_all(&dir);
        out
    }

    #[tokio::test]
    async fn start_runs_in_every_order() {
        for (i, order) in fake::ORDERS.into_iter().enumerate() {
            let (mut app, dir) = test_app(&format!("debug-start-{i}"));
            let mut fakes = with_fake_adapters(&mut app, caps(), order);
            write_run_toml(&app, DEMO);
            let root = app.workspace.root.clone();
            let mut fake = start(&mut app, &mut fakes).await;
            let launch = fake.recv("launch").await;
            assert_eq!(launch["arguments"]["program"], json!(format!("{}/demo", root.display())), "{order:?}");
            assert_eq!(launch["arguments"]["cwd"], json!(root.to_string_lossy()), "{order:?}");
            dap_until(&mut app, |a| a.debug.phase() == Some(Phase::Running)).await;
            assert!(texts(&app).contains(&"Debugging demo with fake".to_string()), "{order:?}");
            assert!(app.debug.active() && !app.debug.suspended(), "{order:?}");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[tokio::test]
    async fn selected_configuration_wins() {
        let (mut app, dir) = test_app("debug-selected");
        let mut fakes = with_fake_adapters(&mut app, caps(), Order::LaunchDeferred);
        let block = |n: &str| {
            format!(
                "[[configs]]\nname = \"{n}\"\ncommand = [\"x\"]\n\n[debug.{n}]\nadapter = \"fake\"\nlaunch = {{ program = \"/p/{n}\" }}\n\n"
            )
        };
        write_run_toml(&app, &(block("a") + &block("b")));
        app.run.selected = Some("b".into());
        let mut fake = start(&mut app, &mut fakes).await;
        assert_eq!(fake.recv("launch").await["arguments"]["program"], "/p/b");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn first_configuration_with_a_block_when_none_selected() {
        let (mut app, dir) = test_app("debug-first-block");
        let mut fakes = with_fake_adapters(&mut app, caps(), Order::LaunchDeferred);
        let text = "[[configs]]\nname = \"a\"\ncommand = [\"x\"]\n\n[[configs]]\nname = \"b\"\ncommand = [\"x\"]\n\n[debug.b]\nadapter = \"fake\"\nlaunch = { program = \"/p/b\" }\n";
        write_run_toml(&app, text);
        let mut fake = start(&mut app, &mut fakes).await;
        assert_eq!(fake.recv("launch").await["arguments"]["program"], "/p/b");
        assert!(texts(&app).contains(&"Debugging b with fake".to_string()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn each_refusal_has_its_toast() {
        let no_block = "[[configs]]\nname = \"demo\"\ncommand = [\"./demo\"]\n";
        let with = |debug: &str| format!("{no_block}\n[debug.demo]\n{debug}\n");
        let warn = |s: &str| (Level::Warn, s.to_string());
        let missing = refused("debug-refuse-gone", DEMO, |a| a.run.selected = Some("gone".into())).await;
        assert_eq!(missing, warn("Run configuration 'gone' no longer exists"));
        let no_table = refused("debug-refuse-table", no_block, |a| a.run.selected = Some("demo".into())).await;
        assert_eq!(no_table, warn("Configuration 'demo' has no [debug.\"demo\"] table in .jetl/run.toml"));
        let none = refused("debug-refuse-none", no_block, |_| {}).await;
        assert_eq!(none, warn("No debug configuration: add [debug.<name>] to .jetl/run.toml"));
        let ghost = refused("debug-refuse-ghost", &with("adapter = \"ghost\""), |_| {}).await;
        assert_eq!(ghost, warn("Debug adapter 'ghost' is not configured, or its command is empty: see [debug.adapters] in config.toml"));
        let off = |a: &mut App| {
            let o = AdapterOverride {
                command: Some(vec!["nonexistent-dap-xyz".into()]),
                languages: Some(vec!["c".into()]),
                launch: None,
                transport: None,
                address: None,
            };
            a.config.debug.adapters.insert("nope".into(), o);
        };
        let nope = refused("debug-refuse-nope", &with("adapter = \"nope\""), off).await;
        assert_eq!(nope, warn("Debug adapter 'nope': nonexistent-dap-xyz not found"));
        let py = |a: &mut App| {
            let o = AdapterOverride { command: Some(vec!["nonexistent-dap-xyz".into()]), ..Default::default() };
            a.config.debug.adapters.insert("debugpy".into(), o);
        };
        let python = refused("debug-refuse-python", &with("language = \"python\""), py).await;
        assert_eq!(python, warn("No debug adapter found for python: nonexistent-dap-xyz not found. See jetl --doctor"));
        let needs_build = warn("Cannot debug 'demo': ${artifact} needs a build step: add build = [...] to its debug table");
        for (i, launch) in ["launch = { program = \"${artifact}\" }", "launch = { program = \"x\", args = [\"-a\", \"${artifact}\"] }"]
            .into_iter()
            .enumerate()
        {
            let text = with(&format!("adapter = \"fake\"\n{launch}"));
            assert_eq!(refused(&format!("debug-refuse-artifact-{i}"), &text, |_| {}).await, needs_build, "{launch}");
        }
        let lang = refused("debug-refuse-language", &with(""), |_| {}).await;
        assert_eq!(lang.0, Level::Warn);
        assert!(lang.1.starts_with("No language for this debug configuration"), "{}", lang.1);
    }

    #[tokio::test]
    async fn a_bad_debug_block_is_shown() {
        let text = "[[configs]]\nname = \"demo\"\ncommand = [\"./demo\"]\n\n[debug.demo]\nlaunch = \"x\"\n";
        let (level, toast) = refused("debug-bad-block", text, |_| {}).await;
        assert_eq!(level, Level::Warn);
        assert!(toast.contains("launch must be a table"), "{toast}");
    }

    #[tokio::test]
    async fn a_cwd_with_a_newline_is_refused() {
        let exact = "Cannot debug 'demo': line break in its working directory";
        let in_block = "[[configs]]\nname = \"demo\"\ncommand = [\"./demo\"]\n\n[debug.demo]\nadapter = \"fake\"\nlaunch = { program = \"x\", cwd = \"/tmp/a\\nshell touch x\" }\n";
        assert_eq!(refused("debug-newline-block", in_block, |_| {}).await, (Level::Warn, exact.to_string()));
        let in_config = "[[configs]]\nname = \"demo\"\ncommand = [\"./demo\"]\ncwd = \"sub\\nshell touch x\"\n\n[debug.demo]\nadapter = \"fake\"\nlaunch = { program = \"x\" }\n";
        assert_eq!(refused("debug-newline-config", in_config, |_| {}).await, (Level::Warn, exact.to_string()));
    }

    #[tokio::test]
    async fn a_program_with_a_line_break_is_refused() {
        let exact = "Cannot debug 'demo': line break in its program";
        let toml = |program: &str| {
            format!(
                "[[configs]]\nname = \"demo\"\ncommand = [\"./demo\"]\n\n[debug.demo]\nadapter = \"fake\"\nlaunch = {{ program = \"{program}\" }}\n"
            )
        };
        assert_eq!(refused("debug-program-lf", &toml("/tmp/a\\nshell touch x"), |_| {}).await, (Level::Warn, exact.to_string()));
        assert_eq!(refused("debug-program-cr", &toml("/tmp/a\\rshell touch x"), |_| {}).await, (Level::Warn, exact.to_string()));
        // The name of the open file is the only untrusted input of a block in the user's own config.
        let open = |app: &mut App| {
            load(app, "a\nshell touch x.c", "int main;\n");
        };
        assert_eq!(refused("debug-program-file", &toml("${file}"), open).await, (Level::Warn, exact.to_string()));
    }

    #[tokio::test]
    async fn a_target_with_a_line_break_is_refused() {
        let exact = "Cannot debug 'demo': line break in its target";
        let toml = "[[configs]]\nname = \"demo\"\ncommand = [\"./demo\"]\n\n[debug.demo]\nadapter = \"fake\"\nrequest = \"attach\"\nlaunch = { target = \"host:1\\nshell touch x\" }\n";
        assert_eq!(refused("debug-target-lf", toml, |_| {}).await, (Level::Warn, exact.to_string()));
    }

    #[tokio::test]
    async fn stop_during_the_choice_ends_the_start() {
        let (mut app, dir, mut fakes, _) = choosing("build-stop-choosing").await;
        // Another dialog overwrote the offer, so Stop is the way out.
        app.dialog = None;
        app.perform(Action::Debug(DebugAction::Stop));
        assert_eq!(last(&app), (Level::Info, "Debug start cancelled".to_string()));
        assert_eq!(title(&app), " Debug: demo · not started ");
        assert!(!app.debug.starting() && app.debug.choice.is_none());
        assert!(fakes.try_recv().is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_cwd_with_spaces_is_not_refused() {
        let (mut app, dir) = test_app("debug-cwd-spaces");
        let mut fakes = with_fake_adapters(&mut app, caps(), Order::LaunchDeferred);
        let text = "[[configs]]\nname = \"demo\"\ncommand = [\"./demo\"]\n\n[debug.demo]\nadapter = \"fake\"\nlaunch = { program = \"x\", cwd = \"/tmp/a b\" }\n";
        write_run_toml(&app, text);
        let mut fake = start(&mut app, &mut fakes).await;
        assert_eq!(fake.recv("launch").await["arguments"]["cwd"], "/tmp/a b");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn language_and_file_come_from_the_active_buffer() {
        let (mut app, dir) = test_app("debug-language");
        let mut fakes = with_fake_adapters(&mut app, caps(), Order::LaunchDeferred);
        let text = "[[configs]]\nname = \"demo\"\ncommand = [\"./demo\"]\n\n[debug.demo]\nlaunch = { program = \"${file}\" }\n";
        write_run_toml(&app, text);
        let path = load(&mut app, "a.rs", "fn main() {}\n");
        let mut fake = start(&mut app, &mut fakes).await;
        assert!(texts(&app).contains(&"Debugging demo with fake".to_string()), "{:?}", texts(&app));
        assert_eq!(fake.recv("launch").await["arguments"]["program"], json!(path.to_string_lossy()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn gdb_gets_the_whole_environment() {
        let (mut app, dir) = test_app("debug-gdb-env");
        let mut fakes = with_fake_adapters(&mut app, caps(), Order::LaunchDeferred);
        // No gdb runs: its command is `sh`, and the connector is the fake.
        app.config.debug.adapters.insert("gdb".into(), AdapterOverride { command: Some(vec!["sh".into()]), ..Default::default() });
        write_run_toml(&app, &DEMO.replace("\"fake\"", "\"gdb\""));
        let mut fake = start(&mut app, &mut fakes).await;
        let launch = fake.recv("launch").await;
        assert!(launch["arguments"]["env"]["PATH"].is_string(), "{launch}");
        drop(fake);
        write_run_toml(&app, DEMO);
        let mut fake = start(&mut app, &mut fakes).await;
        let launch = fake.recv("launch").await;
        assert!(launch["arguments"].get("env").is_none(), "{launch}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn an_adapter_that_cannot_start() {
        let (mut app, dir) = test_app("debug-cannot-start");
        let _fakes = with_fake_adapters(&mut app, caps(), Order::LaunchDeferred);
        app.debug.connector = Connector::Fake(Box::new(|| Err(std::io::Error::other("boom"))));
        write_run_toml(&app, DEMO);
        shift_f9(&mut app);
        dap_until(&mut app, |a| !a.debug.starting()).await;
        assert_eq!(last(&app), (Level::Error, "Debug adapter 'fake' could not start: boom".to_string()));
        assert!(!app.debug.active() && !app.debug.starting());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_real_process_that_exits_ends_the_session() {
        let (mut app, dir) = test_app("debug-real-exit");
        let o = AdapterOverride {
            command: Some(vec!["sh".into(), "-c".into(), "exit 3".into()]),
            languages: Some(vec!["c".into()]),
            launch: None,
            transport: None,
            address: None,
        };
        app.config.debug.adapters.insert("quits".into(), o);
        write_run_toml(&app, &DEMO.replace("\"fake\"", "\"quits\""));
        shift_f9(&mut app);
        handle_next(&mut app, |m| matches!(m, AppMsg::DebugReady { .. })).await;
        assert!(app.debug.active());
        dap_until(&mut app, gone).await;
        assert_eq!(last(&app), (Level::Warn, "Debug session ended: adapter exited".to_string()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Adapter `sock` (client-addr, language c) with `command`, and `DEMO` pointed at it.
    fn socket_adapter(app: &mut App, command: Vec<String>) {
        let o = AdapterOverride {
            command: Some(command),
            languages: Some(vec!["c".into()]),
            transport: Some(Transport::ClientAddr),
            ..Default::default()
        };
        app.config.debug.adapters.insert("sock".into(), o);
        write_run_toml(app, &DEMO.replace("\"fake\"", "\"sock\""));
    }

    /// `sh` writes its `${socket}` to `<dir>/addr` and sleeps; the path reaches it as `$1`, not in the script.
    fn addr_command(dir: &Path) -> Vec<String> {
        let script = format!("echo \"$1\" > {}/addr; exec sleep 30", dir.display());
        ["sh", "-c", script.as_str(), "sh", "${socket}"].map(String::from).to_vec()
    }

    /// The socket path the adapter was given (5 s at most).
    async fn dialed_path(dir: &Path) -> PathBuf {
        for _ in 0..250 {
            if let Ok(t) = std::fs::read_to_string(dir.join("addr"))
                && t.ends_with('\n')
            {
                return PathBuf::from(t.trim_end());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("the adapter never wrote its socket path");
    }

    /// The process group of `pid` is gone within 2 s.
    async fn group_gone(pid: u32) -> bool {
        for _ in 0..100 {
            // SAFETY: kill with signal 0 only checks that the group exists.
            let r = unsafe { libc::kill(-(pid as libc::pid_t), 0) };
            if r == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        false
    }

    #[tokio::test]
    async fn a_client_addr_adapter_dials_the_socket_in_its_command() {
        for (i, order) in fake::ORDERS.into_iter().enumerate() {
            let (mut app, dir) = test_app(&format!("debug-client-addr-{i}"));
            socket_adapter(&mut app, addr_command(&dir));
            shift_f9(&mut app);
            handle_next(&mut app, |m| matches!(m, AppMsg::DebugReady { .. })).await;
            assert!(app.debug.active(), "{order:?}");
            let pid = app.debug.session.as_ref().unwrap().client.pid().expect("a process group");
            let path = dialed_path(&dir).await;
            assert_eq!(path.file_name().unwrap(), "sock", "{order:?}");
            let mut fake = fake::dial(&path, caps(), order).await;
            while fake.next().await["command"] != "configurationDone" {}
            dap_until(&mut app, |a| a.debug.phase() == Some(Phase::Running)).await;
            assert!(!path.parent().unwrap().exists(), "{order:?}: the socket directory goes at the accept");
            ctrl_f2(&mut app);
            cooperate(&mut fake).await;
            dap_until(&mut app, gone).await;
            assert_eq!(last(&app), (Level::Info, "Debug session stopped".to_string()), "{order:?}");
            assert!(group_gone(pid).await, "{order:?}: the adapter's group is still there");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[tokio::test]
    async fn a_client_addr_adapter_that_never_dials_fails_the_start() {
        let (mut app, dir) = test_app("debug-client-addr-never");
        app.debug.connect_wait = Some(Duration::from_millis(300));
        socket_adapter(&mut app, addr_command(&dir));
        shift_f9(&mut app);
        handle_next(&mut app, |m| matches!(m, AppMsg::DebugReady { .. })).await;
        let pid = app.debug.session.as_ref().unwrap().client.pid().expect("a process group");
        let path = dialed_path(&dir).await;
        dap_until(&mut app, gone).await;
        let t = texts(&app);
        let i = t.iter().position(|x| x == "Debug adapter 'sock' did not connect within 300ms").expect("the timeout toast");
        assert_eq!(app.notifications[i].level, Level::Error);
        assert_eq!(last(&app), (Level::Warn, "Debug session ended: adapter exited".to_string()));
        assert!(i < t.len() - 1, "the timeout comes before the end: {t:?}");
        assert!(group_gone(pid).await, "the adapter's group is still there");
        assert!(!path.parent().unwrap().exists(), "the socket directory is gone");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn gdb_with_client_addr_is_refused_and_nothing_starts() {
        let (mut app, dir) = test_app("debug-gdb-client-addr");
        app.debug.connector = Connector::Fake(Box::new(|| panic!("nothing may be started")));
        let o = AdapterOverride {
            command: Some(vec!["sh".into(), "-c".into(), "exec sleep 30".into(), "sh".into(), "${socket}".into()]),
            transport: Some(Transport::ClientAddr),
            ..Default::default()
        };
        app.config.debug.adapters.insert("gdb".into(), o);
        write_run_toml(&app, &DEMO.replace("\"fake\"", "\"gdb\""));
        shift_f9(&mut app);
        dap_until(&mut app, |a| !a.debug.starting()).await;
        assert!(!app.debug.active() && app.debug.session.is_none());
        assert_eq!(
            last(&app),
            (
                Level::Error,
                "Debug adapter 'gdb' could not start: gdb speaks DAP over stdio only; transport = \"client-addr\" is not supported for it"
                    .to_string()
            )
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_client_addr_command_without_a_socket_is_refused() {
        let (mut app, dir) = test_app("debug-client-addr-refused");
        socket_adapter(&mut app, ["sh", "-c", "exec sleep 30"].map(String::from).to_vec());
        shift_f9(&mut app);
        dap_until(&mut app, |a| !a.debug.starting()).await;
        assert!(!app.debug.active() && app.debug.session.is_none());
        assert_eq!(
            last(&app),
            (Level::Error, "Debug adapter 'sock' could not start: transport = \"client-addr\" needs ${socket} in the command".to_string())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Adapter `lis` (listen, language c) with `command` and `address`, and `DEMO` pointed at it.
    fn listen_adapter(app: &mut App, command: Vec<String>, address: Option<String>) {
        let o = AdapterOverride {
            command: Some(command),
            languages: Some(vec!["c".into()]),
            transport: Some(Transport::Listen),
            address,
            ..Default::default()
        };
        app.config.debug.adapters.insert("lis".into(), o);
        write_run_toml(app, &DEMO.replace("\"fake\"", "\"lis\""));
    }

    /// The `Live::listen` address once the dial has succeeded.
    fn resolved(app: &App) -> Option<DialAddr> {
        app.debug.session.as_ref().unwrap().listen.as_ref().unwrap().get().cloned()
    }

    /// Runs to `Running` over `stream`, checks the resolved address and stops the session.
    async fn run_over<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + 'static>(
        app: &mut App,
        stream: S,
        order: Order,
        want: DialAddr,
    ) {
        let pid = app.debug.session.as_ref().unwrap().client.pid().expect("a process group");
        let mut fake = fake::over_stream(stream, caps(), order);
        while fake.next().await["command"] != "configurationDone" {}
        dap_until(app, |a| a.debug.phase() == Some(Phase::Running)).await;
        assert_eq!(resolved(app), Some(want), "{order:?}");
        ctrl_f2(app);
        cooperate(&mut fake).await;
        dap_until(app, gone).await;
        assert_eq!(last(app), (Level::Info, "Debug session stopped".to_string()), "{order:?}");
        assert!(group_gone(pid).await, "{order:?}: the adapter's group is still there");
    }

    #[tokio::test]
    async fn a_listen_adapter_dials_the_address_it_prints() {
        for (i, order) in fake::ORDERS.into_iter().enumerate() {
            // (a) a line on stdout, TCP.
            let (mut app, dir) = test_app(&format!("debug-listen-tcp-{i}"));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let script = "echo \"Debug server listening at 127.0.0.1:$1\"; exec sleep 30";
            let command = ["sh", "-c", script, "sh", addr.port().to_string().as_str()].map(String::from).to_vec();
            listen_adapter(&mut app, command, None);
            shift_f9(&mut app);
            handle_next(&mut app, |m| matches!(m, AppMsg::DebugReady { .. })).await;
            assert!(app.debug.active(), "{order:?}");
            let (stream, _) =
                tokio::time::timeout(Duration::from_secs(5), listener.accept()).await.expect("the adapter dialed in time").unwrap();
            run_over(&mut app, stream, order, DialAddr::Tcp(addr.to_string())).await;
            let _ = std::fs::remove_dir_all(&dir);

            // (b) a line on stderr, unix socket.
            let (mut app, dir) = test_app(&format!("debug-listen-unix-{i}"));
            let path = dir.join("l.sock");
            let listener = tokio::net::UnixListener::bind(&path).unwrap();
            let script = "echo \"Listening for: unix-connect://$1\" >&2; exec sleep 30";
            let command = ["sh", "-c", script, "sh", path.to_str().unwrap()].map(String::from).to_vec();
            listen_adapter(&mut app, command, None);
            shift_f9(&mut app);
            handle_next(&mut app, |m| matches!(m, AppMsg::DebugReady { .. })).await;
            assert!(app.debug.active(), "{order:?}");
            let (stream, _) =
                tokio::time::timeout(Duration::from_secs(5), listener.accept()).await.expect("the adapter dialed in time").unwrap();
            run_over(&mut app, stream, order, DialAddr::Unix(path)).await;
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[tokio::test]
    async fn a_listen_adapter_with_address_dials_it() {
        let (mut app, dir) = test_app("debug-listen-address");
        let path = dir.join("l.sock");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let command = ["sh", "-c", "echo 'listening at 127.0.0.1:1'; exec sleep 30"].map(String::from).to_vec();
        listen_adapter(&mut app, command, Some(format!("unix:{}", path.display())));
        shift_f9(&mut app);
        handle_next(&mut app, |m| matches!(m, AppMsg::DebugReady { .. })).await;
        assert!(app.debug.active());
        let (stream, _) =
            tokio::time::timeout(Duration::from_secs(5), listener.accept()).await.expect("the adapter dialed in time").unwrap();
        run_over(&mut app, stream, Order::LaunchDeferred, DialAddr::Unix(path)).await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_listen_adapter_that_prints_no_address_fails_the_start() {
        let (mut app, dir) = test_app("debug-listen-silent");
        app.debug.connect_wait = Some(Duration::from_millis(300));
        listen_adapter(&mut app, ["sleep", "30"].map(String::from).to_vec(), None);
        shift_f9(&mut app);
        handle_next(&mut app, |m| matches!(m, AppMsg::DebugReady { .. })).await;
        let pid = app.debug.session.as_ref().unwrap().client.pid().expect("a process group");
        dap_until(&mut app, gone).await;
        let t = texts(&app);
        let i = t.iter().position(|x| x == "Debug adapter 'lis' printed no address to connect to within 300ms").expect("the toast");
        assert_eq!(app.notifications[i].level, Level::Error);
        assert_eq!(last(&app), (Level::Warn, "Debug session ended: adapter exited".to_string()));
        assert!(i < t.len() - 1, "the failure comes before the end: {t:?}");
        assert!(group_gone(pid).await, "the adapter's group is still there");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_listen_adapter_that_accepts_nothing_fails_the_start() {
        let (mut app, dir) = test_app("debug-listen-deaf");
        app.debug.connect_wait = Some(Duration::from_millis(300));
        let path = dir.join("none.sock");
        listen_adapter(&mut app, ["sleep", "30"].map(String::from).to_vec(), Some(format!("unix:{}", path.display())));
        shift_f9(&mut app);
        handle_next(&mut app, |m| matches!(m, AppMsg::DebugReady { .. })).await;
        let pid = app.debug.session.as_ref().unwrap().client.pid().expect("a process group");
        dap_until(&mut app, gone).await;
        let t = texts(&app);
        let want = format!("Debug adapter 'lis' did not accept a connection at {} within 300ms", path.display());
        let i = t.iter().position(|x| *x == want).expect("the toast");
        assert_eq!(app.notifications[i].level, Level::Error);
        assert_eq!(last(&app), (Level::Warn, "Debug session ended: adapter exited".to_string()));
        assert!(group_gone(pid).await, "the adapter's group is still there");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn listen_refusals_start_nothing() {
        let cases = [
            ("gdb", Transport::Listen, None, "gdb speaks DAP over stdio only; transport = \"listen\" is not supported for it"),
            ("lis", Transport::Stdio, Some("127.0.0.1:1"), "transport = \"listen\" is the only one that takes address"),
            ("lis", Transport::Listen, Some("nowhere"), "address = \"nowhere\" is not host:port, [v6]:port, unix:/path or /path"),
        ];
        for (i, (name, transport, address, text)) in cases.into_iter().enumerate() {
            let (mut app, dir) = test_app(&format!("debug-listen-refuse-{i}"));
            app.debug.connector = Connector::Fake(Box::new(|| panic!("nothing may be started")));
            let o = AdapterOverride {
                command: Some(vec!["sh".into(), "-c".into(), "exec sleep 30".into()]),
                languages: Some(vec!["c".into()]),
                transport: Some(transport),
                address: address.map(String::from),
                ..Default::default()
            };
            app.config.debug.adapters.insert(name.into(), o);
            write_run_toml(&app, &DEMO.replace("\"fake\"", &format!("\"{name}\"")));
            shift_f9(&mut app);
            dap_until(&mut app, |a| !a.debug.starting()).await;
            assert!(!app.debug.active() && app.debug.session.is_none(), "{text}");
            assert_eq!(last(&app), (Level::Error, format!("Debug adapter '{name}' could not start: {text}")));
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[tokio::test]
    async fn old_session_and_generation_are_dropped() {
        let (mut app, dir, _fakes, _fake) = live("debug-old", Order::LaunchDeferred).await;
        let (generation, id) = (app.workspace.generation, app.debug.session.as_ref().unwrap().id);
        for body in [DapBody::Error("old".into()), DapBody::Ended { reason: "old".into() }] {
            app.dap_msg(DapMsg { generation: generation + 1, session: id, body: body.clone() });
            assert!(!texts(&app).iter().any(|t| t.contains("old")), "generation: {:?}", texts(&app));
            app.dap_msg(DapMsg { generation, session: SessionId(id.0 + 1), body });
            assert!(!texts(&app).iter().any(|t| t.contains("old")), "session: {:?}", texts(&app));
            assert!(app.debug.active());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn ready_of_another_generation_is_dropped() {
        let (mut app, dir) = test_app("debug-ready-generation");
        let mut fakes = with_fake_adapters(&mut app, caps(), Order::LaunchDeferred);
        write_run_toml(&app, DEMO);
        shift_f9(&mut app);
        app.workspace.generation += 1;
        handle_next(&mut app, |m| matches!(m, AppMsg::DebugReady { .. })).await;
        assert!(fakes.try_recv().is_err());
        assert!(!app.debug.active());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_newer_start_wins() {
        let (mut app, dir) = test_app("debug-newer-start");
        let mut fakes = with_fake_adapters(&mut app, caps(), Order::LaunchDeferred);
        write_run_toml(&app, DEMO);
        shift_f9(&mut app);
        shift_f9(&mut app);
        handle_next(&mut app, |m| matches!(m, AppMsg::DebugReady { .. })).await;
        handle_next(&mut app, |m| matches!(m, AppMsg::DebugReady { .. })).await;
        assert!(fakes.try_recv().is_ok());
        assert!(fakes.try_recv().is_err(), "a second adapter was connected");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn stop_ends_with_no_adapter_reply() {
        let (mut app, dir, _fakes, mut fake) = live("debug-stop", Order::LaunchEarly).await;
        app.perform(Action::Debug(crate::actions::DebugAction::Stop));
        fake.recv("terminate").await;
        fake.recv("disconnect").await;
        dap_until(&mut app, gone).await;
        assert_eq!(last(&app), (Level::Info, "Debug session stopped".to_string()));
        assert!(app.notifications.iter().all(|n| n.level != Level::Error));
        app.perform(Action::Debug(crate::actions::DebugAction::Stop));
        assert_eq!(last(&app), (Level::Info, "No debug session is running".to_string()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_second_stop_skips_a_stage() {
        let (mut app, dir, _fakes, mut fake) = live("debug-stop-twice", Order::LaunchEarly).await;
        let began = Instant::now();
        app.perform(Action::Debug(crate::actions::DebugAction::Stop));
        fake.recv("terminate").await;
        app.perform(Action::Debug(crate::actions::DebugAction::Stop));
        fake.recv("disconnect").await;
        // Ignoring the second press would leave the terminate stage to run out, STOP_STAGE after the first press at the earliest.
        assert!(began.elapsed() < STOP_STAGE, "disconnect took {:?}", began.elapsed());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn stop_during_a_start_cancels_it() {
        let (mut app, dir) = test_app("debug-stop-start");
        let mut fakes = with_fake_adapters(&mut app, caps(), Order::LaunchDeferred);
        write_run_toml(&app, DEMO);
        shift_f9(&mut app);
        app.perform(Action::Debug(crate::actions::DebugAction::Stop));
        handle_next(&mut app, |m| matches!(m, AppMsg::DebugReady { .. })).await;
        assert!(fakes.try_recv().is_err());
        assert!(!app.debug.active() && !app.debug.starting());
        assert_eq!(last(&app), (Level::Info, "Debug start cancelled".to_string()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn exit_code_toasts() {
        for (code, level, text) in
            [(3, Level::Warn, "Debug session ended, exit code 3"), (0, Level::Info, "Debug session ended, exit code 0")]
        {
            let (mut app, dir, _fakes, mut fake) = live(&format!("debug-exit-{code}"), Order::LaunchDeferred).await;
            fake.event("stopped", json!({"reason": "breakpoint", "threadId": 1}));
            dap_until(&mut app, |a| a.debug_panel.title(a.debug.phase()).contains("paused (breakpoint)")).await;
            fake.event("exited", json!({"exitCode": code}));
            fake.event("terminated", Value::Null);
            let disconnect = fake.recv("disconnect").await;
            fake.respond(&disconnect, Value::Null);
            dap_until(&mut app, gone).await;
            assert_eq!(last(&app), (level, text.to_string()));
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[tokio::test]
    async fn error_toast() {
        let (mut app, dir, _fakes, _fake) = live("debug-error", Order::LaunchDeferred).await;
        inject(&mut app, DapBody::Error("no program".into()));
        assert_eq!(last(&app), (Level::Error, "no program".to_string()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn ctrl_f2_stops_the_session_then_the_task() {
        let (mut app, dir, _fakes, mut fake) = live("debug-ctrl-f2", Order::LaunchDeferred).await;
        app.run.fake_running("t");
        ctrl_f2(&mut app);
        assert!(app.debug.session.as_ref().unwrap().stop_requested);
        assert!(!app.run.stop_requested());
        cooperate(&mut fake).await;
        dap_until(&mut app, gone).await;
        ctrl_f2(&mut app);
        assert!(app.run.stop_requested());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn contexts_hold_debug_active_only_while_it_applies() {
        let (mut app, dir) = test_app("debug-contexts");
        let mut fakes = with_fake_adapters(&mut app, caps(), Order::LaunchDeferred);
        write_run_toml(&app, DEMO);
        assert!(!app.contexts().contains(&"debug.active"));
        shift_f9(&mut app);
        assert!(app.contexts().contains(&"debug.active"), "during a start");
        dap_until(&mut app, |a| a.debug.phase().is_some_and(|p| p != Phase::Initializing)).await;
        let mut fake = fakes.try_recv().unwrap();
        let v = app.contexts();
        assert_eq!(v.last(), Some(&"global"));
        assert_eq!(v[v.len() - 2], "debug.active", "{v:?}");
        app.dialog = Some(crate::ui::dialog::Dialog::info("x", "y"));
        assert!(!app.contexts().contains(&"debug.active"), "under a dialog");
        app.dialog = None;
        app.perform(Action::Debug(crate::actions::DebugAction::Stop));
        cooperate(&mut fake).await;
        dap_until(&mut app, gone).await;
        assert!(!app.contexts().contains(&"debug.active"), "after Ended");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn stop_shows_its_key() {
        let (app, dir) = test_app("debug-keys");
        for (a, key) in [(crate::actions::DebugAction::Stop, "Ctrl+F2"), (crate::actions::DebugAction::Start, "Shift+F9")] {
            let action = Action::Debug(a);
            assert_eq!(app.keymap.shortcut_for(&action, action.contexts()).as_deref(), Some(key));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_root_switch_stops_gracefully_and_quietly() {
        let (mut app, dir, _fakes, mut fake) = live("debug-root-switch", Order::LaunchDeferred).await;
        let other = dir.join("other");
        std::fs::create_dir_all(&other).unwrap();
        app.do_switch_root(std::fs::canonicalize(&other).unwrap());
        assert!(!app.debug.active());
        cooperate(&mut fake).await;
        fake.closed().await;
        while let Ok(m) = app.bus_rx.try_recv() {
            app.handle_msg(m);
        }
        assert!(!texts(&app).iter().any(|t| t.starts_with("Debug session")), "{:?}", texts(&app));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_root_switch_during_a_start_connects_nothing() {
        let (mut app, dir) = test_app("debug-root-switch-start");
        let mut fakes = with_fake_adapters(&mut app, caps(), Order::LaunchDeferred);
        write_run_toml(&app, DEMO);
        shift_f9(&mut app);
        assert!(app.debug.starting());
        let other = dir.join("other");
        std::fs::create_dir_all(&other).unwrap();
        app.do_switch_root(std::fs::canonicalize(&other).unwrap());
        assert!(!app.debug.starting());
        handle_next(&mut app, |m| matches!(m, AppMsg::DebugReady { result, .. } if result.is_ok())).await;
        assert!(fakes.try_recv().is_err(), "an adapter was connected for the old root");
        assert!(!app.debug.active() && !app.debug.starting());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_second_start_during_a_stop_waits_and_replaces() {
        let (mut app, dir, mut fakes, mut fake1) = live("debug-start-in-stop", Order::LaunchDeferred).await;
        app.perform(Action::Debug(crate::actions::DebugAction::Stop));
        fake1.recv("terminate").await;
        shift_f9(&mut app);
        tokio::time::sleep(Duration::from_millis(200)).await;
        while let Ok(m) = app.bus_rx.try_recv() {
            assert!(!matches!(m, AppMsg::DebugReady { .. }), "the start did not wait");
        }
        fake1.event("terminated", Value::Null);
        let disconnect = fake1.recv("disconnect").await;
        fake1.respond(&disconnect, Value::Null);
        dap_until(&mut app, |a| a.debug.active()).await;
        let mut fake2 = fakes.try_recv().expect("the second adapter");
        fake2.recv("launch").await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_second_start_waits_and_replaces() {
        let (mut app, dir, mut fakes, mut fake1) = live("debug-replace", Order::LaunchDeferred).await;
        shift_f9(&mut app);
        fake1.recv("terminate").await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        while let Ok(m) = app.bus_rx.try_recv() {
            assert!(!matches!(m, AppMsg::DebugReady { .. }), "the start did not wait");
        }
        fake1.event("terminated", Value::Null);
        let disconnect = fake1.recv("disconnect").await;
        fake1.respond(&disconnect, Value::Null);
        dap_until(&mut app, |a| a.debug.active()).await;
        let mut fake2 = fakes.try_recv().expect("the second adapter");
        fake2.recv("launch").await;
        assert!(!texts(&app).contains(&"Debug session stopped".to_string()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn app_shutdown_ends_the_session() {
        let (mut app, dir, _fakes, mut fake) = live("debug-shutdown", Order::LaunchDeferred).await;
        let task = tokio::spawn(async move {
            cooperate(&mut fake).await;
            fake
        });
        app.shutdown().await;
        tokio::time::timeout(Duration::from_secs(1), task).await.expect("in time").expect("cooperated");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- breakpoints (yman 413) ----

    pub(crate) fn setup(name: &str, order: Order) -> (App, PathBuf, UnboundedReceiver<FakeAdapter>) {
        let (mut app, dir) = test_app(name);
        let fakes = with_fake_adapters(&mut app, caps(), order);
        write_run_toml(&app, DEMO);
        (app, dir, fakes)
    }

    /// A live session in `Running`, its snapshot sent; every setBreakpoints so far is taken off the fake and returned.
    pub(crate) async fn running(app: &mut App, fakes: &mut UnboundedReceiver<FakeAdapter>) -> (FakeAdapter, Vec<Value>) {
        app.perform(Action::Debug(DebugAction::Start));
        dap_until(app, |a| a.debug.active()).await;
        let mut fake = fakes.try_recv().expect("connected");
        let mut sets = Vec::new();
        loop {
            let m = fake.next().await;
            if m["command"] == "setBreakpoints" {
                sets.push(m);
            } else if m["command"] == "configurationDone" {
                break;
            }
        }
        dap_until(app, |a| a.debug.phase() == Some(Phase::Running)).await;
        (fake, sets)
    }

    fn lines(m: &Value) -> Vec<i64> {
        m["arguments"]["breakpoints"].as_array().expect("breakpoints").iter().map(|b| b["line"].as_i64().expect("line")).collect()
    }

    fn source(m: &Value) -> String {
        m["arguments"]["source"]["path"].as_str().expect("path").to_string()
    }

    fn toggle(app: &mut App, path: &Path, line: usize) {
        let i = app.editor.index_of(path).unwrap();
        app.editor.buffers[i].toggle_breakpoint_at(line);
    }

    fn state(app: &App, path: &Path, line: usize) -> BreakpointMark {
        let i = app.editor.index_of(path).unwrap();
        app.editor.buffers[i].breakpoints[&line].clone()
    }

    fn keys(app: &App, path: &Path) -> Vec<usize> {
        let i = app.editor.index_of(path).unwrap();
        app.editor.buffers[i].breakpoints.keys().copied().collect()
    }

    /// No request was sent since the last one taken: a mark in a new file `name` makes the very next message that file's.
    async fn assert_quiet(app: &mut App, fake: &mut FakeAdapter, name: &str) {
        let p = load(app, name, "x\n");
        toggle(app, &p, 0);
        app.on_tick();
        let m = fake.next().await;
        assert_eq!(m["command"], "setBreakpoints", "an unexpected request went out: {m}");
        assert_eq!(source(&m), p.to_string_lossy().into_owned());
    }

    fn answer(fake: &FakeAdapter, set: &Value, bps: Value) {
        fake.respond(set, json!({ "breakpoints": bps }));
    }

    pub(crate) fn six(app: &mut App) -> PathBuf {
        load(app, "a.log", "l0\nl1\nl2\nl3\nl4\nl5\n")
    }

    fn answered(app: &mut App, path: &Path, requested: Vec<usize>, result: Vec<crate::dap::protocol::Breakpoint>) {
        inject(app, DapBody::Breakpoints { source: path.to_path_buf(), requested, result });
    }

    fn bp(v: Value) -> crate::dap::protocol::Breakpoint {
        serde_json::from_value(v).unwrap()
    }

    fn changed(app: &mut App, reason: &str, v: Value) {
        inject(app, DapBody::BreakpointChanged(BreakpointEvent { reason: reason.into(), breakpoint: bp(v) }));
    }

    #[tokio::test]
    async fn the_snapshot_goes_before_configuration_in_every_order() {
        for (n, order) in fake::ORDERS.into_iter().enumerate() {
            let (mut app, dir, mut fakes) = setup(&format!("bp-snapshot-{n}"), order);
            let root = app.workspace.root.clone();
            let z = root.join("z.log");
            app.editor.restore_closed_breakpoints(&[(z.clone(), vec![0, 2])]);
            let a = six(&mut app);
            toggle(&mut app, &a, 1);
            toggle(&mut app, &a, 3);
            let b = load(&mut app, "b.log", "x0\nx1\n");
            toggle(&mut app, &b, 0);
            let i = app.editor.index_of(&b).unwrap();
            app.editor.buffers[i].insert("x", TxKind::Typing);
            let (_fake, sets) = running(&mut app, &mut fakes).await;
            let got: Vec<(String, Vec<i64>, bool)> =
                sets.iter().map(|m| (source(m), lines(m), m["arguments"]["sourceModified"].as_bool().unwrap())).collect();
            let s = |p: &Path| p.to_string_lossy().into_owned();
            assert_eq!(got, vec![(s(&a), vec![2, 4], false), (s(&b), vec![1], true), (s(&z), vec![1, 3], false)], "{order:?}");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[tokio::test]
    async fn no_marks_send_no_breakpoints() {
        let (mut app, dir, mut fakes) = setup("bp-none", Order::LaunchEarly);
        let (mut fake, sets) = running(&mut app, &mut fakes).await;
        assert!(sets.is_empty(), "{sets:?}");
        assert_quiet(&mut app, &mut fake, "q1.log").await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_tick_after_the_start_sends_nothing() {
        let (mut app, dir, mut fakes) = setup("bp-tick", Order::LaunchEarly);
        let a = six(&mut app);
        toggle(&mut app, &a, 1);
        let (mut fake, sets) = running(&mut app, &mut fakes).await;
        assert_eq!(sets.len(), 1);
        for _ in 0..3 {
            app.on_tick();
        }
        assert_quiet(&mut app, &mut fake, "q1.log").await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_toggle_sends_the_whole_list_once() {
        let (mut app, dir, mut fakes) = setup("bp-toggle", Order::LaunchEarly);
        let a = six(&mut app);
        toggle(&mut app, &a, 1);
        let (mut fake, _) = running(&mut app, &mut fakes).await;
        toggle(&mut app, &a, 3);
        app.on_tick();
        let m = fake.next().await;
        assert_eq!((m["command"].as_str(), source(&m), lines(&m)), (Some("setBreakpoints"), a.to_string_lossy().into_owned(), vec![2, 4]));
        assert_eq!(m["arguments"]["sourceModified"], json!(false));
        app.on_tick();
        app.on_tick();
        assert_quiet(&mut app, &mut fake, "q1.log").await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_moving_edit_sends_new_lines_marked_modified() {
        let (mut app, dir, mut fakes) = setup("bp-edit", Order::LaunchEarly);
        let a = six(&mut app);
        toggle(&mut app, &a, 1);
        let (mut fake, _) = running(&mut app, &mut fakes).await;
        app.focus.set(PanelId::Editor);
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        app.on_tick();
        let m = fake.next().await;
        assert_eq!((source(&m), lines(&m)), (a.to_string_lossy().into_owned(), vec![3]));
        assert_eq!(m["arguments"]["sourceModified"], json!(true));
        // A save (dirty goes false) and then typing on a line (dirty again): the lines are the same, so nothing goes.
        let i = app.editor.index_of(&a).unwrap();
        app.editor.buffers[i].mark_saved();
        app.on_tick();
        assert_quiet(&mut app, &mut fake, "q1.log").await;
        app.editor.buffers[i].insert("x", TxKind::Typing);
        app.on_tick();
        app.on_tick();
        assert_quiet(&mut app, &mut fake, "q2.log").await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn closing_a_tab_with_marks_sends_nothing() {
        let (mut app, dir, mut fakes) = setup("bp-close-tab", Order::LaunchEarly);
        let a = six(&mut app);
        toggle(&mut app, &a, 1);
        let (mut fake, _) = running(&mut app, &mut fakes).await;
        let i = app.editor.index_of(&a).unwrap();
        app.editor.force_close(i);
        app.on_tick();
        assert_quiet(&mut app, &mut fake, "q1.log").await;
        assert_eq!(app.editor.closed_breakpoints(), vec![(a, vec![1])]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_reopened_file_is_asked_again_once() {
        let (mut app, dir, mut fakes) = setup("bp-reopen", Order::LaunchEarly);
        let a = six(&mut app);
        toggle(&mut app, &a, 1);
        let (mut fake, _) = running(&mut app, &mut fakes).await;
        let i = app.editor.index_of(&a).unwrap();
        app.editor.force_close(i);
        app.on_tick();
        load(&mut app, "a.log", "l0\nl1\nl2\nl3\nl4\nl5\n");
        app.on_tick();
        let m = fake.next().await;
        assert_eq!((m["command"].as_str(), source(&m), lines(&m)), (Some("setBreakpoints"), a.to_string_lossy().into_owned(), vec![2]));
        answer(&fake, &m, json!([{"id": 5, "verified": false, "reason": "pending"}]));
        dap_until(&mut app, |a2| state(a2, &a, 1).state == BpState::Pending).await;
        assert_eq!(state(&app, &a, 1).id, Some(5));
        app.on_tick();
        app.on_tick();
        assert_quiet(&mut app, &mut fake, "q1.log").await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_file_closed_at_the_start_is_asked_on_opening() {
        let (mut app, dir, mut fakes) = setup("bp-open-closed", Order::LaunchEarly);
        let z = app.workspace.root.join("z.log");
        app.editor.restore_closed_breakpoints(&[(z.clone(), vec![1])]);
        let (mut fake, sets) = running(&mut app, &mut fakes).await;
        assert_eq!(sets.len(), 1);
        load(&mut app, "z.log", "a\nb\n");
        app.on_tick();
        let m = fake.next().await;
        assert_eq!((m["command"].as_str(), source(&m), lines(&m)), (Some("setBreakpoints"), z.to_string_lossy().into_owned(), vec![2]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_file_reopened_shorter_sends_where_its_marks_landed() {
        let (mut app, dir, mut fakes) = setup("bp-shorter", Order::LaunchEarly);
        let z = app.workspace.root.join("z.log");
        app.editor.restore_closed_breakpoints(&[(z.clone(), vec![1, 9])]);
        let (mut fake, _) = running(&mut app, &mut fakes).await;
        load(&mut app, "z.log", "a\nb\nc");
        app.on_tick();
        let m = fake.next().await;
        assert_eq!((source(&m), lines(&m)), (z.to_string_lossy().into_owned(), vec![2, 3]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn an_emptied_file_gets_an_empty_list_once() {
        let (mut app, dir, mut fakes) = setup("bp-emptied", Order::LaunchEarly);
        let a = six(&mut app);
        toggle(&mut app, &a, 1);
        let (mut fake, _) = running(&mut app, &mut fakes).await;
        toggle(&mut app, &a, 1);
        app.on_tick();
        let m = fake.next().await;
        assert_eq!((m["command"].as_str(), source(&m), lines(&m)), (Some("setBreakpoints"), a.to_string_lossy().into_owned(), vec![]));
        assert!(!app.debug.session.as_ref().unwrap().sent.contains_key(&a));
        app.on_tick();
        app.on_tick();
        assert_quiet(&mut app, &mut fake, "q1.log").await;
        toggle(&mut app, &a, 2);
        app.on_tick();
        let m = fake.next().await;
        assert_eq!((source(&m), lines(&m)), (a.to_string_lossy().into_owned(), vec![3]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_closed_file_dropped_gets_an_empty_list() {
        let (mut app, dir, mut fakes) = setup("bp-dropped", Order::LaunchEarly);
        let z = app.workspace.root.join("z.log");
        app.editor.restore_closed_breakpoints(&[(z.clone(), vec![1])]);
        let (mut fake, _) = running(&mut app, &mut fakes).await;
        app.editor.close_under(&z);
        app.on_tick();
        let m = fake.next().await;
        assert_eq!((m["command"].as_str(), source(&m), lines(&m)), (Some("setBreakpoints"), z.to_string_lossy().into_owned(), vec![]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_closed_tab_whose_marks_went_gets_an_empty_list() {
        let (mut app, dir, mut fakes) = setup("bp-tab-emptied", Order::LaunchEarly);
        let a = six(&mut app);
        toggle(&mut app, &a, 1);
        let (mut fake, _) = running(&mut app, &mut fakes).await;
        toggle(&mut app, &a, 1);
        let i = app.editor.index_of(&a).unwrap();
        app.editor.force_close(i);
        app.on_tick();
        let m = fake.next().await;
        assert_eq!((m["command"].as_str(), source(&m), lines(&m)), (Some("setBreakpoints"), a.to_string_lossy().into_owned(), vec![]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_rename_clears_the_old_path_and_sends_the_new() {
        let (mut app, dir, mut fakes) = setup("bp-rename", Order::LaunchEarly);
        let a = six(&mut app);
        toggle(&mut app, &a, 1);
        let (mut fake, _) = running(&mut app, &mut fakes).await;
        let m_path = app.workspace.root.join("m.log");
        let theme = app.theme.clone();
        app.editor.retarget(&a, &m_path, &theme);
        app.on_tick();
        let first = fake.next().await;
        assert_eq!((source(&first), lines(&first)), (a.to_string_lossy().into_owned(), vec![]));
        let second = fake.next().await;
        assert_eq!((source(&second), lines(&second)), (m_path.to_string_lossy().into_owned(), vec![2]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn an_open_buffer_with_no_marks_outranks_parked_lines_it_was_sent_for() {
        let (mut app, dir, mut fakes) = setup("bp-outrank", Order::LaunchEarly);
        let z = app.workspace.root.join("z.log");
        app.editor.restore_closed_breakpoints(&[(z.clone(), vec![1])]);
        let u = load(&mut app, "u.log", "one\ntwo\n");
        let (mut fake, sets) = running(&mut app, &mut fakes).await;
        assert_eq!(sets.len(), 1);
        assert_eq!((source(&sets[0]), lines(&sets[0])), (z.to_string_lossy().into_owned(), vec![2]));
        let i = app.editor.index_of(&u).unwrap();
        app.editor.buffers[i].path = Some(z.clone());
        app.on_tick();
        let m = fake.next().await;
        assert_eq!((m["command"].as_str(), source(&m), lines(&m)), (Some("setBreakpoints"), z.to_string_lossy().into_owned(), vec![]));
        app.on_tick();
        app.on_tick();
        assert_quiet(&mut app, &mut fake, "q1.log").await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_toggle_before_initialized_replaces_the_snapshot() {
        let (mut app, dir, mut fakes) = setup("bp-before-init", Order::LaunchDeferred);
        let a = six(&mut app);
        toggle(&mut app, &a, 1);
        app.perform(Action::Debug(DebugAction::Start));
        dap_until(&mut app, |x| x.debug.active()).await;
        toggle(&mut app, &a, 3);
        app.on_tick();
        let mut fake = fakes.try_recv().expect("connected");
        let m = fake.recv("setBreakpoints").await;
        assert_eq!(lines(&m), vec![2, 4]);
        assert_eq!(fake.next().await["command"], "configurationDone");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn results_map_onto_the_requested_lines() {
        let (mut app, dir, mut fakes) = setup("bp-map", Order::LaunchEarly);
        let a = six(&mut app);
        for l in 1..=4 {
            toggle(&mut app, &a, l);
        }
        let (fake, sets) = running(&mut app, &mut fakes).await;
        answer(
            &fake,
            &sets[0],
            json!([
                {"id": 1, "verified": true, "line": 2},
                {"id": 2, "verified": false, "reason": "pending"},
                {"verified": false, "reason": "failed", "message": "no code"},
                {"id": 4, "verified": true, "line": 7}
            ]),
        );
        dap_until(&mut app, |x| state(x, &a, 4).state == BpState::Verified).await;
        let m = |state, id, adapter_line, message: Option<&str>| BreakpointMark {
            state,
            id,
            adapter_line,
            message: message.map(Into::into),
            ..Default::default()
        };
        assert_eq!(state(&app, &a, 1), m(BpState::Verified, Some(1), None, None));
        assert_eq!(state(&app, &a, 2), m(BpState::Pending, Some(2), None, None));
        assert_eq!(state(&app, &a, 3), m(BpState::Failed, None, None, Some("no code")));
        assert_eq!(state(&app, &a, 4), m(BpState::Verified, Some(4), Some(6), None));
        assert_eq!(keys(&app, &a), vec![1, 2, 3, 4]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn failed_wins_over_verified_and_line_zero_says_nothing() {
        let (mut app, dir, _fakes, _fake) = live("bp-failed-wins", Order::LaunchEarly).await;
        let a = six(&mut app);
        toggle(&mut app, &a, 1);
        toggle(&mut app, &a, 2);
        answered(
            &mut app,
            &a,
            vec![1, 2],
            vec![bp(json!({"verified": true, "reason": "failed"})), bp(json!({"verified": true, "line": 0}))],
        );
        assert_eq!(state(&app, &a, 1).state, BpState::Failed);
        assert_eq!((state(&app, &a, 2).state, state(&app, &a, 2).adapter_line), (BpState::Verified, None));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn an_answer_replaces_the_mark_whole() {
        let (mut app, dir, _fakes, _fake) = live("bp-whole", Order::LaunchEarly).await;
        let a = six(&mut app);
        toggle(&mut app, &a, 1);
        let i = app.editor.index_of(&a).unwrap();
        app.editor.buffers[i].breakpoints.insert(
            1,
            BreakpointMark {
                state: BpState::Failed,
                id: Some(9),
                adapter_line: Some(7),
                message: Some("old".into()),
                ..Default::default()
            },
        );
        answered(&mut app, &a, vec![1], vec![bp(json!({"verified": true}))]);
        assert_eq!(state(&app, &a, 1), BreakpointMark { state: BpState::Verified, ..Default::default() });
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_short_answer_leaves_the_rest() {
        let (mut app, dir, _fakes, _fake) = live("bp-short", Order::LaunchEarly).await;
        let a = six(&mut app);
        toggle(&mut app, &a, 1);
        toggle(&mut app, &a, 2);
        answered(&mut app, &a, vec![1, 2], vec![bp(json!({"id": 1, "verified": true}))]);
        assert_eq!(state(&app, &a, 1).state, BpState::Verified);
        assert_eq!(state(&app, &a, 2), BreakpointMark::default());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn an_answer_after_the_marks_moved_is_dropped() {
        let (mut app, dir, _fakes, mut fake) = live("bp-moved", Order::LaunchEarly).await;
        let a = six(&mut app);
        toggle(&mut app, &a, 1);
        toggle(&mut app, &a, 2);
        app.focus.set(PanelId::Editor);
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(keys(&app, &a), vec![2, 3]);
        // The answer is for the marks before the edit, and no tick registered a newer request: neither mark takes it.
        answered(
            &mut app,
            &a,
            vec![1, 2],
            vec![bp(json!({"id": 1, "verified": true})), bp(json!({"id": 2, "verified": false, "reason": "pending"}))],
        );
        assert_eq!(state(&app, &a, 2), BreakpointMark::default());
        assert_eq!(state(&app, &a, 3), BreakpointMark::default());
        // The next tick asks again for the moved lines, and that answer lands on both.
        app.on_tick();
        let m = fake.recv("setBreakpoints").await;
        assert_eq!(lines(&m), vec![3, 4]);
        answer(&fake, &m, json!([{"id": 1, "verified": true}, {"id": 2, "verified": true}]));
        dap_until(&mut app, |x| state(x, &a, 3).state == BpState::Verified).await;
        assert_eq!(state(&app, &a, 2).state, BpState::Verified);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn an_answer_touches_neither_a_closed_file_nor_a_gone_mark() {
        let (mut app, dir, _fakes, _fake) = live("bp-gone", Order::LaunchEarly).await;
        let root = app.workspace.root.clone();
        answered(&mut app, &root.join("nope.log"), vec![1], vec![bp(json!({"verified": true}))]);
        let a = six(&mut app);
        toggle(&mut app, &a, 1);
        toggle(&mut app, &a, 2);
        // Mark 1 went after the request for [1, 2]: the marks no longer match it, the whole answer is dropped.
        toggle(&mut app, &a, 1);
        answered(
            &mut app,
            &a,
            vec![1, 2],
            vec![bp(json!({"id": 1, "verified": true})), bp(json!({"id": 2, "verified": false, "reason": "pending"}))],
        );
        assert_eq!(keys(&app, &a), vec![2]);
        assert_eq!(state(&app, &a, 2), BreakpointMark::default());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_failed_request_leaves_the_marks_and_shows_its_toast() {
        let (mut app, dir, mut fakes) = setup("bp-request-fails", Order::LaunchEarly);
        let a = six(&mut app);
        toggle(&mut app, &a, 1);
        let (fake, sets) = running(&mut app, &mut fakes).await;
        fake.respond_error(&sets[0], "boom");
        dap_until(&mut app, |x| texts(x).contains(&"setBreakpoints: boom".to_string())).await;
        assert_eq!(app.notifications.iter().find(|n| n.text == "setBreakpoints: boom").unwrap().level, Level::Error);
        assert_eq!(state(&app, &a, 1), BreakpointMark::default());
        assert!(app.debug.active());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn gdb_pending_then_three_changes() {
        let (mut app, dir, mut fakes) = setup("bp-gdb", Order::LaunchDeferred);
        let a = six(&mut app);
        toggle(&mut app, &a, 2);
        let (mut fake, sets) = running(&mut app, &mut fakes).await;
        answer(&fake, &sets[0], json!([{"id": 1, "verified": false, "reason": "pending"}]));
        dap_until(&mut app, |x| state(x, &a, 2).state == BpState::Pending).await;
        assert_eq!(state(&app, &a, 2).adapter_line, None);
        for _ in 0..3 {
            fake.event("breakpoint", json!({"reason": "changed", "breakpoint": {"id": 1, "verified": true, "line": 3}}));
        }
        dap_until(&mut app, |x| state(x, &a, 2).state == BpState::Verified).await;
        assert_eq!(state(&app, &a, 2).adapter_line, None);
        assert_quiet(&mut app, &mut fake, "q1.log").await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_changed_event_finds_the_mark_by_id_in_any_buffer() {
        let (mut app, dir, _fakes, _fake) = live("bp-by-id", Order::LaunchEarly).await;
        let a = six(&mut app);
        let b = load(&mut app, "b.log", "b0\nb1\nb2\nb3\n");
        toggle(&mut app, &a, 1);
        toggle(&mut app, &b, 2);
        answered(&mut app, &a, vec![1], vec![bp(json!({"id": 1, "verified": false, "reason": "pending"}))]);
        answered(&mut app, &b, vec![2], vec![bp(json!({"id": 2, "verified": false, "reason": "pending"}))]);
        let a_before = state(&app, &a, 1);
        changed(&mut app, "changed", json!({"id": 2, "verified": true, "line": 9}));
        let m = state(&app, &b, 2);
        assert_eq!((m.state, m.adapter_line), (BpState::Verified, Some(8)));
        assert_eq!(keys(&app, &b), vec![2]);
        assert_eq!(state(&app, &a, 1), a_before);
        changed(&mut app, "changed", json!({"id": 2, "verified": true}));
        assert_eq!(state(&app, &b, 2).adapter_line, Some(8));
        changed(&mut app, "changed", json!({"id": 2, "verified": false, "reason": "pending"}));
        assert_eq!(state(&app, &b, 2).state, BpState::Pending);
        let (a_now, b_now) = (state(&app, &a, 1), state(&app, &b, 2));
        changed(&mut app, "changed", json!({"id": 99, "verified": true, "line": 3}));
        changed(&mut app, "changed", json!({"verified": true, "line": 3}));
        assert_eq!((state(&app, &a, 1), state(&app, &b, 2)), (a_now, b_now));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_removed_event_leaves_the_mark_failed_on_its_line() {
        let (mut app, dir, mut fakes) = setup("bp-removed", Order::LaunchEarly);
        let a = six(&mut app);
        toggle(&mut app, &a, 1);
        let (mut fake, _) = running(&mut app, &mut fakes).await;
        answered(&mut app, &a, vec![1], vec![bp(json!({"id": 1, "verified": true}))]);
        assert_eq!(state(&app, &a, 1).state, BpState::Verified);
        changed(&mut app, "removed", json!({"id": 1, "verified": true, "line": 2}));
        let want = BreakpointMark {
            state: BpState::Failed,
            id: None,
            adapter_line: None,
            message: Some("removed by the debug adapter".into()),
            ..Default::default()
        };
        assert_eq!(state(&app, &a, 1), want);
        assert_eq!(keys(&app, &a), vec![1]);
        changed(&mut app, "changed", json!({"id": 1, "verified": true, "line": 2}));
        assert_eq!(state(&app, &a, 1), want);
        assert_quiet(&mut app, &mut fake, "q1.log").await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn ended_resets_the_states() {
        let (mut app, dir, mut fakes) = setup("bp-ended", Order::LaunchEarly);
        let a = six(&mut app);
        toggle(&mut app, &a, 1);
        let (mut fake, sets) = running(&mut app, &mut fakes).await;
        answer(&fake, &sets[0], json!([{"id": 3, "verified": true}]));
        dap_until(&mut app, |x| state(x, &a, 1).state == BpState::Verified).await;
        fake.event("terminated", Value::Null);
        let disconnect = fake.recv("disconnect").await;
        fake.respond(&disconnect, Value::Null);
        dap_until(&mut app, gone).await;
        assert_eq!(state(&app, &a, 1), BreakpointMark::default());
        assert_eq!(keys(&app, &a), vec![1]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_replace_resets_the_states_at_once() {
        let (mut app, dir, mut fakes) = setup("bp-replace", Order::LaunchEarly);
        let a = six(&mut app);
        toggle(&mut app, &a, 1);
        let (mut fake1, sets) = running(&mut app, &mut fakes).await;
        answer(&fake1, &sets[0], json!([{"id": 3, "verified": true}]));
        dap_until(&mut app, |x| state(x, &a, 1).state == BpState::Verified).await;
        app.perform(Action::Debug(DebugAction::Start));
        assert_eq!(state(&app, &a, 1), BreakpointMark::default());
        cooperate(&mut fake1).await;
        dap_until(&mut app, |x| x.debug.active()).await;
        let mut fake2 = fakes.try_recv().expect("the second adapter");
        assert_eq!(lines(&fake2.recv("setBreakpoints").await), vec![2]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_replace_whose_start_is_refused_leaves_no_old_state() {
        let (mut app, dir, mut fakes) = setup("bp-replace-refused", Order::LaunchEarly);
        let a = six(&mut app);
        toggle(&mut app, &a, 1);
        let (mut fake1, sets) = running(&mut app, &mut fakes).await;
        answer(&fake1, &sets[0], json!([{"id": 3, "verified": true}]));
        dap_until(&mut app, |x| state(x, &a, 1).state == BpState::Verified).await;
        write_run_toml(&app, "");
        app.perform(Action::Debug(DebugAction::Start));
        cooperate(&mut fake1).await;
        handle_next(&mut app, |m| matches!(m, AppMsg::DebugReady { .. })).await;
        assert_eq!(state(&app, &a, 1), BreakpointMark::default());
        assert!(!app.debug.active());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_root_switch_resets_the_states() {
        let (mut app, dir, mut fakes) = setup("bp-root", Order::LaunchEarly);
        let a = six(&mut app);
        toggle(&mut app, &a, 1);
        let (fake, sets) = running(&mut app, &mut fakes).await;
        answer(&fake, &sets[0], json!([{"id": 3, "verified": true}]));
        dap_until(&mut app, |x| state(x, &a, 1).state == BpState::Verified).await;
        app.debug_root_changed();
        assert_eq!(state(&app, &a, 1), BreakpointMark::default());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn an_old_sessions_answer_is_dropped() {
        let (mut app, dir, mut fakes) = setup("bp-old-answer", Order::LaunchEarly);
        let a = six(&mut app);
        toggle(&mut app, &a, 1);
        let (_fake, _) = running(&mut app, &mut fakes).await;
        let (generation, id) = (app.workspace.generation, app.debug.session.as_ref().unwrap().id);
        let body = DapBody::Breakpoints { source: a.clone(), requested: vec![1], result: vec![bp(json!({"id": 1, "verified": true}))] };
        app.dap_msg(DapMsg { generation, session: SessionId(id.0 + 1), body });
        assert_eq!(state(&app, &a, 1), BreakpointMark::default());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- stepping and the execution point (yman 414) ----

    use crate::actions::{AppAction, EditorAction, GitAction, HistoryAction, MergeAction};
    use crate::dispatch::Dispatch;
    use crate::ui::focus::ToolWindowId;

    const F7: KeyCode = KeyCode::F(7);
    const F8: KeyCode = KeyCode::F(8);
    const F9: KeyCode = KeyCode::F(9);

    fn key(code: KeyCode, mods: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, mods)
    }

    fn press(app: &mut App, code: KeyCode) {
        app.handle_key(key(code, KeyModifiers::NONE));
    }

    /// What `key` is in the current focus and session state.
    fn action_of(app: &mut App, key: KeyEvent) -> Option<Action> {
        let c = app.contexts();
        match app.dispatcher.dispatch(key, &c, Some(app.mode), &app.keymap) {
            Dispatch::Action(a) => Some(a),
            _ => None,
        }
    }

    fn frame(path: &Path, line: i64) -> Value {
        json!({"id": 0, "name": "main", "line": line, "column": 0, "source": {"path": path.to_string_lossy()}})
    }

    fn epoch_of(app: &App) -> u64 {
        app.debug.session.as_ref().unwrap().epoch
    }

    fn thread_of(app: &App) -> Option<i64> {
        app.debug_panel.thread()
    }

    fn point(app: &App) -> Option<(PathBuf, usize)> {
        app.editor.execution_point().map(|p| (p.path.clone(), p.line))
    }

    /// Like `dap_until`, and a file read for a stop is handled too.
    async fn pump_until(app: &mut App, done: impl Fn(&App) -> bool) {
        while !done(app) {
            handle_next(app, |m| matches!(m, AppMsg::Dap(_) | AppMsg::DebugReady { .. } | AppMsg::FileLoaded { .. })).await;
        }
    }

    /// The adapter reports a stop on `thread` and answers the stack with one `frame`.
    async fn stop(app: &mut App, fake: &mut FakeAdapter, thread: i64, frame: Value) {
        stop_frames(app, fake, thread, vec![frame], json!([{"id": thread, "name": "t"}])).await;
    }

    /// A stop on `thread` whose stack is `frames` and whose thread list is `threads`; both answered, not yet handled.
    async fn stop_frames(app: &mut App, fake: &mut FakeAdapter, thread: i64, frames: Vec<Value>, threads: Value) {
        let before = epoch_of(app);
        fake.event("stopped", json!({"reason": "breakpoint", "threadId": thread}));
        pump_until(app, |a| epoch_of(a) > before).await;
        let req = fake.recv("stackTrace").await;
        assert_eq!(req["arguments"]["threadId"], thread);
        fake.respond(&req, json!({"stackFrames": frames}));
        let req = fake.recv("threads").await;
        fake.respond(&req, json!({"threads": threads}));
    }

    /// `stop_frames`, handled up to the thread list: the stack answer came first, so it has been handled too.
    async fn stop_listed(app: &mut App, fake: &mut FakeAdapter, thread: i64, frames: Vec<Value>, threads: Value) {
        stop_frames(app, fake, thread, frames, threads).await;
        pump_until(app, |a| !a.debug_panel.threads().is_empty()).await;
    }

    fn frame_at(id: i64, name: &str, path: &Path, line: i64) -> Value {
        json!({"id": id, "name": name, "line": line, "column": 1, "source": {"path": path.to_string_lossy()}})
    }

    /// A stop at `path` on the 1-based `line`, handled up to the point being set.
    async fn stop_at(app: &mut App, fake: &mut FakeAdapter, thread: i64, path: &Path, line: i64) {
        stop(app, fake, thread, frame(path, line)).await;
        let want = (path.to_path_buf(), (line - 1) as usize);
        pump_until(app, |a| point(a).as_ref() == Some(&want)).await;
    }

    /// A running session stopped on thread 7 at `path`:`line`.
    pub(crate) async fn paused(app: &mut App, fakes: &mut UnboundedReceiver<FakeAdapter>, path: &Path, line: i64) -> FakeAdapter {
        let (mut fake, _) = running(app, fakes).await;
        stop_at(app, &mut fake, 7, path, line).await;
        fake
    }

    #[tokio::test]
    async fn suspended_keys_by_focus() {
        let (mut app, dir, mut fakes) = setup("step-keys", Order::LaunchEarly);
        let a = six(&mut app);
        let _fake = paused(&mut app, &mut fakes, &a, 3).await;
        let dbg = |d| Some(Action::Debug(d));
        let shift = KeyModifiers::SHIFT;
        let steps = |app: &mut App, f7: Option<Action>, what: &str| {
            assert_eq!(action_of(app, key(F7, KeyModifiers::NONE)), f7, "{what}: F7");
            assert_eq!(action_of(app, key(F8, KeyModifiers::NONE)), dbg(DebugAction::StepOver), "{what}: F8");
        };
        app.focus.set(PanelId::Editor);
        steps(&mut app, dbg(DebugAction::StepInto), "editor");
        assert_eq!(action_of(&mut app, key(F9, KeyModifiers::NONE)), dbg(DebugAction::Resume));
        assert_eq!(action_of(&mut app, key(F8, shift)), dbg(DebugAction::StepOut));
        assert_eq!(action_of(&mut app, key(KeyCode::F(10), KeyModifiers::ALT)), dbg(DebugAction::ShowExecutionPoint));
        for (panel, f7, name) in [
            (PanelId::Git, Some(Action::Git(GitAction::NextHunk)), "git"),
            (PanelId::LocalHistory, Some(Action::History(HistoryAction::NextChange)), "local history"),
            (PanelId::Project, dbg(DebugAction::StepInto), "project"),
        ] {
            app.focus.set(panel);
            steps(&mut app, f7, name);
            if panel != PanelId::Project {
                assert_eq!(action_of(&mut app, key(F9, KeyModifiers::NONE)), dbg(DebugAction::Resume), "{name}: F9");
                assert_eq!(action_of(&mut app, key(F8, shift)), dbg(DebugAction::StepOut), "{name}: Shift+F8");
            }
        }
        app.focus.set(PanelId::Editor);
        let texts = crate::git::merge::MergeTexts { base: "x\n".into(), ours: "y\n".into(), theirs: "z\n".into() };
        app.editor.open_merge(a.clone(), "a.log".into(), texts, ["main".into(), "dev".into()], "x\n".into(), &app.theme);
        assert!(app.editor.merge_active());
        steps(&mut app, Some(Action::Editor(EditorAction::Merge(MergeAction::NextConflict))), "merge");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn running_keys_are_unchanged() {
        let (mut app, dir, mut fakes) = setup("step-keys-running", Order::LaunchEarly);
        let a = six(&mut app);
        let _ = running(&mut app, &mut fakes).await;
        assert_eq!(app.debug.phase(), Some(Phase::Running));
        app.focus.set(PanelId::Editor);
        assert_eq!(action_of(&mut app, key(F7, KeyModifiers::NONE)), Some(Action::Editor(EditorAction::NextChange)));
        for (code, mods) in
            [(F8, KeyModifiers::NONE), (F9, KeyModifiers::NONE), (F8, KeyModifiers::SHIFT), (KeyCode::F(10), KeyModifiers::ALT)]
        {
            assert_eq!(action_of(&mut app, key(code, mods)), None, "{code:?} {mods:?}");
        }
        app.focus.set(PanelId::Git);
        assert_eq!(action_of(&mut app, key(F7, KeyModifiers::NONE)), Some(Action::Git(GitAction::NextHunk)));
        assert_eq!(action_of(&mut app, key(F8, KeyModifiers::NONE)), None);
        let _ = (a, std::fs::remove_dir_all(&dir));
    }

    #[tokio::test]
    async fn a_dialog_or_palette_stack_has_no_debug_suspended() {
        let (mut app, dir, mut fakes) = setup("step-keys-overlay", Order::LaunchEarly);
        let a = six(&mut app);
        let _fake = paused(&mut app, &mut fakes, &a, 3).await;
        assert!(app.contexts().contains(&"debug.suspended"));
        app.dialog = Some(crate::ui::dialog::Dialog::info("x", "y"));
        assert!(!app.contexts().contains(&"debug.suspended"));
        assert_eq!(action_of(&mut app, key(F8, KeyModifiers::NONE)), None);
        app.dialog = None;
        app.perform(Action::App(AppAction::OpenPalette(crate::actions::PaletteKind::Actions)));
        assert!(app.palette.is_some());
        assert!(!app.contexts().contains(&"debug.suspended"));
        assert_eq!(action_of(&mut app, key(F8, KeyModifiers::NONE)), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn the_focused_terminal_keeps_the_step_keys() {
        let (mut app, dir, mut fakes) = setup("step-terminal", Order::LaunchEarly);
        let a = six(&mut app);
        let mut fake = paused(&mut app, &mut fakes, &a, 3).await;
        app.perform(Action::App(AppAction::ToggleToolWindow(ToolWindowId::Terminal)));
        app.start_terminal(10, 60);
        assert!(app.focus.is(PanelId::Terminal));
        press(&mut app, F8);
        assert_eq!(app.debug.phase(), Some(Phase::Suspended));
        assert_quiet(&mut app, &mut fake, "q1.log").await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_stop_asks_the_stack_of_its_thread() {
        for (n, order) in fake::ORDERS.into_iter().enumerate() {
            let (mut app, dir, mut fakes) = setup(&format!("step-ask-{n}"), order);
            let a = six(&mut app);
            let (mut fake, _) = running(&mut app, &mut fakes).await;
            fake.event("stopped", json!({"reason": "breakpoint", "threadId": 7}));
            pump_until(&mut app, |x| thread_of(x) == Some(7)).await;
            let req = fake.recv("stackTrace").await;
            assert_eq!(req["arguments"], json!({"threadId": 7, "startFrame": 0, "levels": 20}), "{order:?}");
            let _ = (a, std::fs::remove_dir_all(&dir));
        }
    }

    #[tokio::test]
    async fn frame_id_zero_and_column_zero_set_the_point() {
        let (mut app, dir, mut fakes) = setup("step-frame-zero", Order::LaunchEarly);
        let a = six(&mut app);
        let _fake = paused(&mut app, &mut fakes, &a, 3).await;
        assert_eq!(point(&app), Some((a.clone(), 2)));
        assert_eq!(app.editor.active_path(), Some(a.as_path()));
        assert_eq!(app.editor.active_buffer().unwrap().cursor_line_col().0, 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_relative_source_path_joins_the_root() {
        let (mut app, dir, mut fakes) = setup("step-relative", Order::LaunchEarly);
        let a = six(&mut app);
        let (mut fake, _) = running(&mut app, &mut fakes).await;
        let f = json!({"id": 1, "name": "main", "line": 2, "column": 1, "source": {"path": "a.log"}});
        stop(&mut app, &mut fake, 7, f).await;
        pump_until(&mut app, |x| point(x).is_some()).await;
        assert_eq!(point(&app), Some((app.workspace.root.join("a.log"), 1)));
        assert_eq!(a, app.workspace.root.join("a.log"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_stop_without_a_thread_asks_threads_first() {
        let (mut app, dir, mut fakes) = setup("step-no-thread", Order::LaunchEarly);
        let a = six(&mut app);
        let (mut fake, _) = running(&mut app, &mut fakes).await;
        fake.event("stopped", json!({"reason": "pause"}));
        pump_until(&mut app, |x| epoch_of(x) > 0).await;
        let threads = fake.recv("threads").await;
        fake.respond(&threads, json!({"threads": [{"id": 4}, {"id": 9}]}));
        pump_until(&mut app, |x| thread_of(x) == Some(4)).await;
        let req = fake.recv("stackTrace").await;
        assert_eq!(req["arguments"]["threadId"], 4);
        fake.respond(&req, json!({"stackFrames": [frame(&a, 2)]}));
        pump_until(&mut app, |x| point(x).is_some()).await;
        press(&mut app, F8);
        assert_eq!(fake.recv("next").await["arguments"]["threadId"], 4);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_stop_without_a_thread_refuses_to_step_until_known() {
        let (mut app, dir, mut fakes) = setup("step-unknown-thread", Order::LaunchEarly);
        let _ = six(&mut app);
        let (mut fake, _) = running(&mut app, &mut fakes).await;
        fake.event("stopped", json!({"reason": "pause"}));
        pump_until(&mut app, |x| x.debug.suspended() && epoch_of(x) > 0).await;
        let _threads = fake.recv("threads").await;
        press(&mut app, F8);
        assert_eq!(last(&app), (Level::Info, "The paused thread is not known yet".to_string()));
        // Only the new `threads` request goes out, no `next`.
        let _again = fake.recv("threads").await;
        assert_quiet(&mut app, &mut fake, "q1.log").await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_failed_threads_answer_is_asked_again_by_a_step_key() {
        let (mut app, dir, mut fakes) = setup("step-threads-retry", Order::LaunchEarly);
        let a = six(&mut app);
        let (mut fake, _) = running(&mut app, &mut fakes).await;
        fake.event("stopped", json!({"reason": "pause"}));
        pump_until(&mut app, |x| x.debug.suspended() && epoch_of(x) > 0).await;
        let first = fake.recv("threads").await;
        fake.respond_error(&first, "boom");
        pump_until(&mut app, |x| texts(x).iter().any(|t| t.starts_with("Could not read the threads"))).await;
        press(&mut app, F8);
        assert_eq!(last(&app), (Level::Info, "The paused thread is not known yet".to_string()));
        let again = fake.recv("threads").await;
        fake.respond(&again, json!({"threads": [{"id": 4}]}));
        pump_until(&mut app, |x| thread_of(x) == Some(4)).await;
        let stack = fake.recv("stackTrace").await;
        assert_eq!(stack["arguments"]["threadId"], 4);
        fake.respond(&stack, json!({"stackFrames": [frame(&a, 2)]}));
        pump_until(&mut app, |x| point(x).is_some()).await;
        press(&mut app, F8);
        // `fake.recv` skips other messages, so `next` as the very next one is read with `next()`.
        let m = fake.next().await;
        assert_eq!((m["command"].as_str(), m["arguments"]["threadId"].as_i64()), (Some("next"), Some(4)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn no_threads_warns() {
        let (mut app, dir, mut fakes) = setup("step-no-threads", Order::LaunchEarly);
        let _ = six(&mut app);
        let (mut fake, _) = running(&mut app, &mut fakes).await;
        fake.event("stopped", json!({"reason": "pause"}));
        pump_until(&mut app, |x| epoch_of(x) > 0).await;
        let threads = fake.recv("threads").await;
        fake.respond(&threads, json!({"threads": []}));
        pump_until(&mut app, |x| texts(x).contains(&"The adapter reports no threads".to_string())).await;
        assert_eq!(last(&app), (Level::Warn, "The adapter reports no threads".to_string()));
        assert_eq!(point(&app), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn no_source_path_toasts_and_sets_no_point() {
        let (mut app, dir, mut fakes) = setup("step-no-source", Order::LaunchEarly);
        let a = six(&mut app);
        let (mut fake, _) = running(&mut app, &mut fakes).await;
        let p = a.to_string_lossy().into_owned();
        let cases = [
            json!({"id": 0, "name": "main", "line": 3, "column": 0}),
            json!({"id": 0, "name": "main", "line": 3, "column": 0, "source": {"name": "a.log"}}),
            json!({"id": 0, "name": "main", "line": 0, "column": 0, "source": {"path": p}}),
            json!({"id": 0, "name": "main", "line": 3, "column": 0, "source": {"path": p, "sourceReference": 5}}),
            json!({"id": 0, "name": "main", "line": 3, "column": 0, "source": {"path": ""}}),
        ];
        let toast = "Paused in main, no source".to_string();
        for (n, case) in cases.into_iter().enumerate() {
            // A point from an earlier stop has to go.
            stop_at(&mut app, &mut fake, 7, &a, 2).await;
            let before = texts(&app).iter().filter(|t| **t == toast).count();
            stop(&mut app, &mut fake, 7, case).await;
            pump_until(&mut app, |x| texts(x).iter().filter(|t| **t == toast).count() > before).await;
            assert_eq!(point(&app), None, "case {n}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn no_frames_warns() {
        let (mut app, dir, mut fakes) = setup("step-no-frames", Order::LaunchEarly);
        let a = six(&mut app);
        let (mut fake, _) = running(&mut app, &mut fakes).await;
        stop_at(&mut app, &mut fake, 7, &a, 2).await;
        let before = epoch_of(&app);
        fake.event("stopped", json!({"reason": "step", "threadId": 7}));
        pump_until(&mut app, |x| epoch_of(x) > before).await;
        let req = fake.recv("stackTrace").await;
        fake.respond(&req, json!({"stackFrames": []}));
        pump_until(&mut app, |x| point(x).is_none()).await;
        assert_eq!(last(&app), (Level::Warn, "Paused, the adapter reports no stack".to_string()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn an_unopened_file_opens_at_the_frame() {
        let (mut app, dir, mut fakes) = setup("step-unopened", Order::LaunchEarly);
        let _ = six(&mut app);
        let b = app.workspace.root.join("b.log");
        std::fs::write(&b, "b0\nb1\nb2\nb3\n").unwrap();
        let (mut fake, _) = running(&mut app, &mut fakes).await;
        assert!(app.editor.index_of(&b).is_none());
        stop(&mut app, &mut fake, 7, frame(&b, 3)).await;
        pump_until(&mut app, |x| x.editor.index_of(&b).is_some()).await;
        assert_eq!(app.editor.active_path(), Some(b.as_path()));
        assert_eq!(app.editor.active_buffer().unwrap().cursor_line_col().0, 2);
        assert_eq!(point(&app), Some((b, 2)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_stale_stack_answer_is_dropped() {
        let (mut app, dir, mut fakes) = setup("step-stale", Order::LaunchEarly);
        let a = six(&mut app);
        let (mut fake, _) = running(&mut app, &mut fakes).await;
        fake.event("stopped", json!({"reason": "breakpoint", "threadId": 7}));
        pump_until(&mut app, |x| thread_of(x) == Some(7)).await;
        let old = fake.recv("stackTrace").await;
        press(&mut app, F8);
        let _next = fake.recv("next").await;
        fake.respond(&old, json!({"stackFrames": [frame(&a, 3)]}));
        fake.event("stopped", json!({"reason": "breakpoint", "threadId": 8}));
        pump_until(&mut app, |x| thread_of(x) == Some(8)).await;
        assert_eq!(point(&app), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_stale_stack_error_gives_no_toast() {
        let (mut app, dir, mut fakes) = setup("step-stale-error", Order::LaunchEarly);
        let _ = six(&mut app);
        let (mut fake, _) = running(&mut app, &mut fakes).await;
        fake.event("stopped", json!({"reason": "breakpoint", "threadId": 7}));
        pump_until(&mut app, |x| thread_of(x) == Some(7)).await;
        let old = fake.recv("stackTrace").await;
        press(&mut app, F8);
        let _next = fake.recv("next").await;
        // gdb's answer to a stack request for a thread that has run on.
        fake.respond_error(&old, "list index out of range");
        fake.event("stopped", json!({"reason": "breakpoint", "threadId": 8}));
        pump_until(&mut app, |x| thread_of(x) == Some(8)).await;
        assert!(texts(&app).iter().all(|t| !t.starts_with("Could not")), "{:?}", texts(&app));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_stack_answer_outside_suspended_is_ignored() {
        let (mut app, dir, mut fakes) = setup("step-answer-stopping", Order::LaunchEarly);
        let a = six(&mut app);
        let b = app.workspace.root.join("b.log");
        std::fs::write(&b, "b0\nb1\nb2\nb3\n").unwrap();
        let _ = running(&mut app, &mut fakes).await;
        let line = app.editor.active_buffer().unwrap().cursor_line_col().0;
        let tabs = app.editor.buffers.len();
        inject(&mut app, DapBody::Phase(Phase::Stopping));
        let tag = DapTag { epoch: epoch_of(&app), kind: TagKind::StackTrace { thread: 7 } };
        inject(&mut app, DapBody::Response { tag, result: Ok(json!({"stackFrames": [frame(&b, 3)]})) });
        // A file read, if one was started, lands here.
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        assert_eq!(point(&app), None);
        assert!(app.editor.index_of(&b).is_none());
        assert_eq!(app.editor.buffers.len(), tabs);
        assert_eq!(app.editor.active_path(), Some(a.as_path()));
        assert_eq!(app.editor.active_buffer().unwrap().cursor_line_col().0, line);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn the_point_clears_on_running() {
        let (mut app, dir, mut fakes) = setup("step-clear-running", Order::LaunchEarly);
        let a = six(&mut app);
        let mut fake = paused(&mut app, &mut fakes, &a, 3).await;
        press(&mut app, F8);
        pump_until(&mut app, |x| point(x).is_none()).await;
        let next = fake.recv("next").await;
        fake.respond(&next, json!({}));
        stop_at(&mut app, &mut fake, 7, &a, 4).await;
        fake.event("continued", json!({"threadId": 7}));
        pump_until(&mut app, |x| point(x).is_none()).await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn the_point_clears_on_end() {
        let (mut app, dir, mut fakes) = setup("step-clear-end", Order::LaunchEarly);
        let a = six(&mut app);
        let mut fake = paused(&mut app, &mut fakes, &a, 3).await;
        fake.event("terminated", Value::Null);
        let disconnect = fake.recv("disconnect").await;
        fake.respond(&disconnect, Value::Null);
        dap_until(&mut app, gone).await;
        assert_eq!(point(&app), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn the_point_clears_on_a_new_start() {
        let (mut app, dir, mut fakes) = setup("step-clear-start", Order::LaunchEarly);
        let a = six(&mut app);
        let _fake = paused(&mut app, &mut fakes, &a, 3).await;
        app.perform(Action::Debug(DebugAction::Start));
        assert_eq!(point(&app), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn the_point_clears_on_a_root_switch() {
        let (mut app, dir, mut fakes) = setup("step-clear-root", Order::LaunchEarly);
        let a = six(&mut app);
        let _fake = paused(&mut app, &mut fakes, &a, 3).await;
        app.debug_root_changed();
        assert_eq!(point(&app), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn the_step_keys_send_their_command_with_the_thread() {
        let (mut app, dir, mut fakes) = setup("step-commands", Order::LaunchEarly);
        let a = six(&mut app);
        let mut fake = paused(&mut app, &mut fakes, &a, 2).await;
        let keys = [
            (key(F8, KeyModifiers::NONE), "next"),
            (key(F7, KeyModifiers::NONE), "stepIn"),
            (key(F8, KeyModifiers::SHIFT), "stepOut"),
            (key(F9, KeyModifiers::NONE), "continue"),
        ];
        for (n, (k, command)) in keys.into_iter().enumerate() {
            app.handle_key(k);
            let req = fake.recv(command).await;
            assert_eq!(req["arguments"]["threadId"], 7, "{command}");
            fake.respond(&req, json!({}));
            pump_until(&mut app, |x| point(x).is_none()).await;
            stop_at(&mut app, &mut fake, 7, &a, 3 + n as i64).await;
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn the_second_stops_thread_is_used() {
        let (mut app, dir, mut fakes) = setup("step-second-thread", Order::LaunchEarly);
        let a = six(&mut app);
        let mut fake = paused(&mut app, &mut fakes, &a, 2).await;
        stop_at(&mut app, &mut fake, 8, &a, 4).await;
        press(&mut app, F8);
        assert_eq!(fake.recv("next").await["arguments"]["threadId"], 8);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_step_key_needs_a_pause() {
        let (mut app, dir, mut fakes) = setup("step-needs-pause", Order::LaunchEarly);
        let _ = six(&mut app);
        let (mut fake, _) = running(&mut app, &mut fakes).await;
        app.perform(Action::Debug(DebugAction::StepOver));
        assert_eq!(last(&app), (Level::Info, "No paused debug session".to_string()));
        assert_quiet(&mut app, &mut fake, "q1.log").await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn pause_with_a_known_thread() {
        let (mut app, dir, mut fakes) = setup("pause-known", Order::LaunchEarly);
        let a = six(&mut app);
        let mut fake = paused(&mut app, &mut fakes, &a, 2).await;
        press(&mut app, F9);
        dap_until(&mut app, |x| x.debug.phase() == Some(Phase::Running)).await;
        app.perform(Action::Debug(DebugAction::Pause));
        assert_eq!(fake.recv("pause").await["arguments"]["threadId"], 7);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn pause_with_no_known_thread_asks_threads() {
        let (mut app, dir, mut fakes) = setup("pause-unknown", Order::LaunchEarly);
        let _ = six(&mut app);
        let (mut fake, _) = running(&mut app, &mut fakes).await;
        app.perform(Action::Debug(DebugAction::Pause));
        let threads = fake.recv("threads").await;
        fake.respond(&threads, json!({"threads": [{"id": 3}]}));
        dap_until(&mut app, |x| thread_of(x) == Some(3)).await;
        assert_eq!(fake.recv("pause").await["arguments"]["threadId"], 3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn pause_when_not_running_refuses() {
        let (mut app, dir, mut fakes) = setup("pause-refuses", Order::LaunchEarly);
        let a = six(&mut app);
        let mut fake = paused(&mut app, &mut fakes, &a, 2).await;
        app.perform(Action::Debug(DebugAction::Pause));
        assert_eq!(last(&app), (Level::Info, "No running debug session".to_string()));
        assert_quiet(&mut app, &mut fake, "q1.log").await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_failed_stack_answer_warns() {
        let (mut app, dir, mut fakes) = setup("step-failed-stack", Order::LaunchEarly);
        let _ = six(&mut app);
        let (mut fake, _) = running(&mut app, &mut fakes).await;
        fake.event("stopped", json!({"reason": "breakpoint", "threadId": 7}));
        pump_until(&mut app, |x| thread_of(x) == Some(7)).await;
        let req = fake.recv("stackTrace").await;
        fake.respond_error(&req, "boom");
        pump_until(&mut app, |x| texts(x).iter().any(|t| t.starts_with("Could not read the stack"))).await;
        assert_eq!(last(&app), (Level::Warn, "Could not read the stack: boom".to_string()));
        assert_eq!(point(&app), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A step refused with the check's answer given; the stack the refused thread still has.
    async fn refuse_step_out(app: &mut App, fake: &mut FakeAdapter, message: &str) -> Value {
        app.handle_key(key(F8, KeyModifiers::SHIFT));
        let req = fake.recv("stepOut").await;
        fake.respond_error(&req, message);
        let ask = fake.recv("stackTrace").await;
        assert_eq!(ask["arguments"]["levels"], 1);
        ask
    }

    #[tokio::test]
    async fn a_refused_step_returns_to_the_pause() {
        let (mut app, dir, mut fakes) = setup("step-refused-stopped", Order::LaunchEarly);
        let a = six(&mut app);
        let mut fake = paused(&mut app, &mut fakes, &a, 2).await;
        let message = "\"finish\" not meaningful in the outermost frame.";
        let before = epoch_of(&app);
        let ask = refuse_step_out(&mut app, &mut fake, message).await;
        fake.respond(&ask, json!({"stackFrames": [frame(&a, 2)]}));
        // The resume bumped the epoch once and the returned stop bumps it again; both reach the App.
        pump_until(&mut app, |x| epoch_of(x) == before + 2).await;
        assert_eq!(app.debug.phase(), Some(Phase::Suspended));
        let req = fake.recv("stackTrace").await;
        assert_eq!(req["arguments"]["levels"], 20);
        fake.respond(&req, json!({"stackFrames": [frame(&a, 2)]}));
        let req = fake.recv("threads").await;
        fake.respond(&req, json!({"threads": [{"id": 7, "name": "t"}]}));
        pump_until(&mut app, |x| point(x) == Some((a.clone(), 1))).await;
        assert!(texts(&app).contains(&format!("stepOut: {message}")), "{:?}", texts(&app));
        assert_eq!(thread_of(&app), Some(7));
        press(&mut app, F8);
        fake.recv("next").await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_refused_step_of_a_program_not_stopped_stays_running() {
        let (mut app, dir, mut fakes) = setup("step-refused-running", Order::LaunchEarly);
        let a = six(&mut app);
        let mut fake = paused(&mut app, &mut fakes, &a, 2).await;
        let ask = refuse_step_out(&mut app, &mut fake, "Command aborted.").await;
        fake.respond_error(&ask, "notStopped");
        pump_until(&mut app, |x| texts(x).iter().any(|t| t == "stepOut: Command aborted.")).await;
        // The Pause round trip proves the machine is Running and still accepts it.
        app.perform(Action::Debug(DebugAction::Pause));
        fake.recv("pause").await;
        assert_eq!(point(&app), None);
        assert_eq!(app.debug.phase(), Some(Phase::Running));
        assert!(!texts(&app).iter().any(|t| t.starts_with("Could not read")), "{:?}", texts(&app));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn an_answer_refused_at_shutdown_is_silent() {
        let (mut app, dir, _fakes, _fake) = live("step-shutdown-answer", Order::LaunchEarly).await;
        inject(&mut app, DapBody::Phase(Phase::Stopping));
        let before = texts(&app);
        let tag = DapTag { epoch: 0, kind: TagKind::StackTrace { thread: 7 } };
        inject(&mut app, DapBody::Response { tag, result: Err("not available".into()) });
        assert_eq!(texts(&app), before);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn show_execution_point_returns_and_focuses_the_editor() {
        let (mut app, dir, mut fakes) = setup("step-show", Order::LaunchEarly);
        let a = six(&mut app);
        let _fake = paused(&mut app, &mut fakes, &a, 3).await;
        app.editor.goto_line(1, 1);
        assert_eq!(app.editor.active_buffer().unwrap().cursor_line_col().0, 0);
        app.focus.set(PanelId::Git);
        app.handle_key(key(KeyCode::F(10), KeyModifiers::ALT));
        assert_eq!(app.editor.active_buffer().unwrap().cursor_line_col().0, 2);
        assert!(app.focus.is(PanelId::Editor));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn show_execution_point_with_none_toasts() {
        let (mut app, dir) = test_app("step-show-none");
        app.perform(Action::Debug(DebugAction::ShowExecutionPoint));
        assert_eq!(last(&app), (Level::Info, "No execution point".to_string()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_stop_leaves_focus_in_the_panel() {
        let (mut app, dir, mut fakes) = setup("step-focus", Order::LaunchEarly);
        let a = six(&mut app);
        let b = app.workspace.root.join("b.log");
        std::fs::write(&b, "b0\nb1\nb2\nb3\n").unwrap();
        let (mut fake, _) = running(&mut app, &mut fakes).await;
        app.editor.goto_line(1, 1);
        app.focus.set(PanelId::Git);
        stop_at(&mut app, &mut fake, 7, &a, 3).await;
        assert!(app.focus.is(PanelId::Git));
        assert_eq!(app.editor.active_buffer().unwrap().cursor_line_col().0, 2);
        // The same with a file that is not open yet.
        stop(&mut app, &mut fake, 7, frame(&b, 2)).await;
        pump_until(&mut app, |x| x.editor.index_of(&b).is_some() && point(x) == Some((b.clone(), 1))).await;
        assert_eq!(app.editor.active_path(), Some(b.as_path()));
        assert!(app.focus.is(PanelId::Git));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_breakpoint_cleared_while_paused_goes_out_before_continue() {
        let (mut app, dir, mut fakes) = setup("step-cleared-bp", Order::LaunchEarly);
        let a = six(&mut app);
        toggle(&mut app, &a, 1);
        let mut fake = paused(&mut app, &mut fakes, &a, 2).await;
        toggle(&mut app, &a, 1);
        // No tick between the toggle and the key.
        press(&mut app, F9);
        let m = fake.next().await;
        assert_eq!((m["command"].as_str(), source(&m), lines(&m)), (Some("setBreakpoints"), a.to_string_lossy().into_owned(), vec![]));
        assert_eq!(fake.next().await["command"], "continue");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_breakpoint_cleared_while_paused_goes_out_before_a_step() {
        let (mut app, dir, mut fakes) = setup("step-cleared-bp-step", Order::LaunchEarly);
        let a = six(&mut app);
        toggle(&mut app, &a, 1);
        let mut fake = paused(&mut app, &mut fakes, &a, 2).await;
        toggle(&mut app, &a, 1);
        press(&mut app, F8);
        let m = fake.next().await;
        assert_eq!((m["command"].as_str(), source(&m), lines(&m)), (Some("setBreakpoints"), a.to_string_lossy().into_owned(), vec![]));
        assert_eq!(fake.next().await["command"], "next");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn no_sync_after_the_phase_ended() {
        let (mut app, dir, mut fakes) = setup("step-no-sync-ended", Order::LaunchEarly);
        let a = six(&mut app);
        toggle(&mut app, &a, 1);
        let _ = running(&mut app, &mut fakes).await;
        inject(&mut app, DapBody::Phase(Phase::Ended));
        let before = app.debug.session.as_ref().unwrap().sent.clone();
        toggle(&mut app, &a, 3);
        app.on_tick();
        assert_eq!(app.debug.session.as_ref().unwrap().sent, before);
        let _ = std::fs::remove_dir_all(&dir);
    }
    // ---- the Debug window and its Console (yman 415) ----

    fn console(app: &App) -> Vec<String> {
        app.debug_panel.texts().into_iter().map(String::from).collect()
    }

    fn output(fake: &FakeAdapter, category: &str, text: &str) {
        fake.event("output", json!({"category": category, "output": text}));
    }

    #[tokio::test]
    async fn program_output_reaches_the_console_without_telemetry() {
        let (mut app, dir, _fakes, fake) = live("console-output", Order::LaunchDeferred).await;
        output(&fake, "telemetry", "secret\n");
        output(&fake, "stdout", "x=3 \u{1F600}\n");
        console_until(&mut app, |a| console(a).contains(&"x=3 \u{1F600}".to_string())).await;
        assert_eq!(console(&app), ["x=3 \u{1F600}"], "telemetry is not shown");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn the_tail_is_kept_after_the_session_ended() {
        let (mut app, dir, _fakes, mut fake) = live("console-tail", Order::LaunchDeferred).await;
        output(&fake, "stdout", "tail");
        fake.event("terminated", Value::Null);
        let disconnect = fake.recv("disconnect").await;
        fake.respond(&disconnect, Value::Null);
        console_until(&mut app, gone).await;
        console_until(&mut app, |a| console(a).contains(&"tail".to_string())).await;
        assert!(app.debug.session.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn stale_console_lines_are_dropped() {
        let (mut app, dir, _fakes, _fake) = live("console-stale", Order::LaunchDeferred).await;
        let (generation, session) = (app.workspace.generation, app.debug_panel.session().expect("a session"));
        let batch = |generation, session, text: &str| AppMsg::DebugOutput { generation, session, lines: vec![RunLine::plain(text)] };
        app.handle_msg(batch(generation.wrapping_sub(1), session, "old generation"));
        app.handle_msg(batch(generation, SessionId(session.0 + 1), "other session"));
        assert!(console(&app).is_empty(), "{:?}", console(&app));
        app.handle_msg(batch(generation, session, "current"));
        assert_eq!(console(&app), ["current"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_new_start_and_a_root_switch_empty_the_console() {
        let (mut app, dir, mut fakes, mut fake1) = live("console-replace", Order::LaunchDeferred).await;
        let first = app.debug_panel.session().unwrap();
        output(&fake1, "stdout", "first run\n");
        console_until(&mut app, |a| !console(a).is_empty()).await;
        shift_f9(&mut app);
        cooperate(&mut fake1).await;
        console_until(&mut app, |a| a.debug.active()).await;
        let _fake2 = fakes.try_recv().expect("the second adapter");
        assert_ne!(app.debug_panel.session(), Some(first));
        assert!(console(&app).is_empty(), "{:?}", console(&app));
        assert_eq!(app.debug_panel.title(app.debug.phase()), " Debug: demo · starting ");
        app.debug_panel.push(vec![RunLine::plain("second run")]);
        app.debug_root_changed();
        assert!(console(&app).is_empty());
        assert_eq!(app.debug_panel.title(None), " Debug ");
        assert_eq!(app.debug_panel.session(), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn the_first_start_shows_the_window_and_leaves_focus() {
        let (mut app, dir, mut fakes) = setup("window-first", Order::LaunchDeferred);
        assert!(!app.layout.is_visible(ToolWindowId::Debug));
        app.focus.set(PanelId::Editor);
        let mut fake = start(&mut app, &mut fakes).await;
        assert!(app.layout.is_visible(ToolWindowId::Debug));
        assert!(app.focus.is(PanelId::Editor), "the window takes no focus");
        // Hidden by the user, a later start leaves it hidden.
        dap_until(&mut app, |a| a.debug.phase().is_some_and(|p| p != Phase::Initializing)).await;
        app.layout.hide(ToolWindowId::Debug);
        app.perform(Action::Debug(DebugAction::Stop));
        cooperate(&mut fake).await;
        dap_until(&mut app, gone).await;
        let _fake2 = start(&mut app, &mut fakes).await;
        assert!(!app.layout.is_visible(ToolWindowId::Debug));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_window_the_debug_window_replaces_gives_up_focus() {
        let (mut app, dir, mut fakes) = setup("window-replaces", Order::LaunchDeferred);
        let dock = app.layout.dock_of(ToolWindowId::Run);
        app.layout.move_to_dock(ToolWindowId::Debug, dock);
        app.layout.show(ToolWindowId::Run);
        app.focus.set(PanelId::Run);
        let _fake = start(&mut app, &mut fakes).await;
        assert!(app.layout.is_visible(ToolWindowId::Debug));
        assert!(!app.layout.is_visible(ToolWindowId::Run));
        assert!(app.focus.is(PanelId::Editor));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn alt_f5_shows_focuses_and_hides() {
        let (mut app, dir) = test_app("window-alt-f5");
        let alt_f5 = key(KeyCode::F(5), KeyModifiers::ALT);
        assert!(!app.layout.is_visible(ToolWindowId::Debug));
        app.handle_key(alt_f5);
        assert!(app.layout.is_visible(ToolWindowId::Debug));
        assert!(app.focus.is(PanelId::Debug));
        app.handle_key(alt_f5);
        assert!(!app.layout.is_visible(ToolWindowId::Debug));
        assert!(app.focus.is(PanelId::Editor));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn f_keys_step_with_the_window_focused() {
        let (mut app, dir, mut fakes) = setup("window-f-keys", Order::LaunchEarly);
        let a = six(&mut app);
        let mut fake = paused(&mut app, &mut fakes, &a, 3).await;
        app.focus.set(PanelId::Debug);
        let ctx = app.contexts();
        let at = |name: &str| ctx.iter().position(|c| *c == name).unwrap_or_else(|| panic!("{name} not in {ctx:?}"));
        assert!(at("debug.suspended") < at("debug"), "{ctx:?}");
        for (n, (code, mods, command)) in [
            (F8, KeyModifiers::NONE, "next"),
            (F7, KeyModifiers::NONE, "stepIn"),
            (F8, KeyModifiers::SHIFT, "stepOut"),
            (F9, KeyModifiers::NONE, "continue"),
        ]
        .into_iter()
        .enumerate()
        {
            app.handle_key(key(code, mods));
            let req = fake.recv(command).await;
            fake.respond(&req, json!({}));
            pump_until(&mut app, |x| point(x).is_none()).await;
            stop_at(&mut app, &mut fake, 7, &a, 4 + n as i64).await;
            assert!(app.focus.is(PanelId::Debug), "{command}: focus stays");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_stop_shows_in_the_title_and_not_as_a_toast() {
        let (mut app, dir, mut fakes) = setup("window-title", Order::LaunchEarly);
        let a = six(&mut app);
        let mut fake = paused(&mut app, &mut fakes, &a, 3).await;
        assert!(app.debug_panel.title(app.debug.phase()).contains("paused (breakpoint)"));
        assert!(app.layout.is_visible(ToolWindowId::Debug));
        assert!(texts(&app).iter().all(|t| !t.starts_with("Paused (")), "{:?}", texts(&app));
        press(&mut app, F9);
        let req = fake.recv("continue").await;
        fake.respond(&req, json!({}));
        pump_until(&mut app, |x| point(x).is_none() && x.debug.phase() == Some(Phase::Running)).await;
        assert_eq!(app.debug_panel.title(app.debug.phase()), " Debug: demo · running ");
        assert_eq!(app.debug_panel.title(Some(Phase::Suspended)), " Debug: demo · paused ", "the reason went with the pause");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_stop_with_the_window_hidden_is_a_toast() {
        let (mut app, dir, mut fakes) = setup("window-hidden-stop", Order::LaunchEarly);
        let a = six(&mut app);
        let (mut fake, _) = running(&mut app, &mut fakes).await;
        app.layout.hide(ToolWindowId::Debug);
        stop_at(&mut app, &mut fake, 7, &a, 3).await;
        assert!(texts(&app).contains(&"Paused (breakpoint)".to_string()), "{:?}", texts(&app));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_stop_under_another_maximized_window_is_a_toast() {
        let (mut app, dir, mut fakes) = setup("window-covered-stop", Order::LaunchEarly);
        let a = six(&mut app);
        let (mut fake, _) = running(&mut app, &mut fakes).await;
        app.layout.toggle_maximize(ToolWindowId::Project);
        assert_eq!(app.layout.maximized_window(), Some(ToolWindowId::Project));
        assert!(app.layout.is_visible(ToolWindowId::Debug));
        stop_at(&mut app, &mut fake, 7, &a, 3).await;
        assert!(texts(&app).contains(&"Paused (breakpoint)".to_string()), "{:?}", texts(&app));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_stop_with_the_window_itself_maximized_is_no_toast() {
        let (mut app, dir, mut fakes) = setup("window-maximized-stop", Order::LaunchEarly);
        let a = six(&mut app);
        let (mut fake, _) = running(&mut app, &mut fakes).await;
        app.layout.toggle_maximize(ToolWindowId::Debug);
        assert_eq!(app.layout.maximized_window(), Some(ToolWindowId::Debug));
        stop_at(&mut app, &mut fake, 7, &a, 3).await;
        assert!(texts(&app).iter().all(|t| !t.starts_with("Paused (")), "{:?}", texts(&app));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_breakpoint_verdict_is_written_once() {
        let (mut app, dir, mut fakes) = setup("console-verdict", Order::LaunchEarly);
        let a = six(&mut app);
        toggle(&mut app, &a, 1);
        let _ = running(&mut app, &mut fakes).await;
        // The adapter put it on its 1-based line 4.
        answered(&mut app, &a, vec![1], vec![bp(json!({"id": 1, "verified": true, "line": 4}))]);
        assert_eq!(console(&app), ["Breakpoint a.log:2 moved to line 4"]);
        // Whole-list answers repeat: nothing new.
        answered(&mut app, &a, vec![1], vec![bp(json!({"id": 1, "verified": true, "line": 4}))]);
        assert_eq!(console(&app).len(), 1);
        // Verified where it was asked, and pending: nothing to say.
        answered(&mut app, &a, vec![1], vec![bp(json!({"id": 1, "verified": true, "line": 2}))]);
        answered(&mut app, &a, vec![1], vec![bp(json!({"id": 1, "verified": false}))]);
        assert_eq!(console(&app).len(), 1);
        // A failure carries the adapter's words.
        answered(&mut app, &a, vec![1], vec![bp(json!({"verified": false, "reason": "failed", "message": "no code"}))]);
        assert_eq!(console(&app)[1], "Breakpoint a.log:2 failed: no code");
        // A file with no open buffer has no marks and writes nothing.
        let closed = app.workspace.root.join("closed.log");
        answered(&mut app, &closed, vec![0], vec![bp(json!({"verified": false, "reason": "failed", "message": "x"}))]);
        assert_eq!(console(&app).len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_breakpoint_event_writes_its_verdict_once() {
        let (mut app, dir, mut fakes) = setup("console-event", Order::LaunchEarly);
        let a = six(&mut app);
        toggle(&mut app, &a, 1);
        let _ = running(&mut app, &mut fakes).await;
        answered(&mut app, &a, vec![1], vec![bp(json!({"id": 1, "verified": false, "reason": "pending"}))]);
        assert!(console(&app).is_empty(), "{:?}", console(&app));
        for _ in 0..3 {
            changed(&mut app, "changed", json!({"id": 1, "verified": true, "line": 4}));
        }
        assert_eq!(console(&app), ["Breakpoint a.log:2 moved to line 4"]);
        // The answer repeats the state the event set.
        answered(&mut app, &a, vec![1], vec![bp(json!({"id": 1, "verified": true, "line": 4}))]);
        assert_eq!(console(&app).len(), 1);
        // On its own line a verified one says nothing.
        changed(&mut app, "changed", json!({"id": 1, "verified": true, "line": 2}));
        assert_eq!(console(&app).len(), 1);
        // A real change back.
        changed(&mut app, "changed", json!({"id": 1, "verified": true, "line": 4}));
        assert_eq!(console(&app).len(), 2);
        changed(&mut app, "changed", json!({"id": 1, "verified": false, "reason": "failed", "message": "no code"}));
        assert_eq!(console(&app).last().map(String::as_str), Some("Breakpoint a.log:2 failed: no code"));
        let len = console(&app).len();
        for _ in 0..2 {
            changed(&mut app, "removed", json!({"id": 1, "verified": true}));
        }
        assert_eq!(console(&app).len(), len + 1);
        assert_eq!(console(&app).last().map(String::as_str), Some("Breakpoint a.log:2 failed: removed by the debug adapter"));
        // No mark has that id, and an event with no id names no mark.
        changed(&mut app, "changed", json!({"id": 99, "verified": false, "reason": "failed"}));
        changed(&mut app, "changed", json!({"verified": false, "reason": "failed"}));
        assert_eq!(console(&app).len(), len + 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn an_event_names_the_file_its_mark_is_in() {
        let (mut app, dir, mut fakes) = setup("console-event-file", Order::LaunchEarly);
        let a = load(&mut app, "a.log", "l0\nl1\nl2\nl3\nl4\n");
        let b = load(&mut app, "b.log", "l0\nl1\nl2\nl3\nl4\n");
        toggle(&mut app, &a, 0);
        toggle(&mut app, &b, 0);
        let _ = running(&mut app, &mut fakes).await;
        answered(&mut app, &a, vec![0], vec![bp(json!({"id": 1, "verified": false, "reason": "pending"}))]);
        answered(&mut app, &b, vec![0], vec![bp(json!({"id": 2, "verified": false, "reason": "pending"}))]);
        changed(&mut app, "changed", json!({"id": 2, "verified": true, "line": 4}));
        assert_eq!(console(&app), ["Breakpoint b.log:1 moved to line 4"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    const NOT_PLACED_4: &str = "Breakpoint a.log:4 not placed: no code loaded for this line";

    /// Marks on lines 1 and 3 (0-based; 1-based 2 and 4) answered pending, ids 1 and 2; the first then placed on 2.
    async fn two_marks_one_placed(name: &str) -> (App, PathBuf, FakeAdapter, PathBuf) {
        let (mut app, dir, mut fakes) = setup(name, Order::LaunchEarly);
        let a = six(&mut app);
        toggle(&mut app, &a, 1);
        toggle(&mut app, &a, 3);
        let (fake, _) = running(&mut app, &mut fakes).await;
        answered(
            &mut app,
            &a,
            vec![1, 3],
            vec![
                bp(json!({"id": 1, "verified": false, "reason": "pending"})),
                bp(json!({"id": 2, "verified": false, "reason": "pending"})),
            ],
        );
        changed(&mut app, "changed", json!({"id": 1, "verified": true, "line": 2}));
        (app, dir, fake, a)
    }

    #[tokio::test]
    async fn a_breakpoint_never_placed_is_told_once_at_the_first_stop() {
        let (mut app, dir, mut fake, a) = two_marks_one_placed("console-unplaced-stop").await;
        stop_at(&mut app, &mut fake, 7, &a, 2).await;
        assert_eq!(console(&app), [NOT_PLACED_4]);
        stop_at(&mut app, &mut fake, 7, &a, 2).await;
        assert_eq!(console(&app).len(), 1);
        inject(&mut app, DapBody::Exited(0));
        assert_eq!(console(&app).len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_breakpoint_told_as_never_placed_writes_nothing_when_placed_later() {
        let (mut app, dir, mut fake, a) = two_marks_one_placed("console-unplaced-later").await;
        stop_at(&mut app, &mut fake, 7, &a, 2).await;
        assert_eq!(console(&app), [NOT_PLACED_4]);
        changed(&mut app, "changed", json!({"id": 2, "verified": true}));
        assert_eq!(console(&app), [NOT_PLACED_4]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_breakpoint_never_placed_is_told_when_the_program_ends() {
        let (mut app, dir, _fake, _a) = two_marks_one_placed("console-unplaced-exit").await;
        inject(&mut app, DapBody::Exited(0));
        assert_eq!(console(&app), [NOT_PLACED_4]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- a program that did not start (yman 416) ----

    const NOT_STARTED_TEXT: &str = "The program did not start: check launch.program and launch.cwd";

    /// A session under an adapter named `gdb`, in `Running`: its command is `sh` and the connector is the fake, so no gdb runs.
    async fn gdb_running(name: &str) -> (App, PathBuf, UnboundedReceiver<FakeAdapter>, FakeAdapter) {
        let (mut app, dir) = test_app(name);
        let mut fakes = with_fake_adapters(&mut app, caps(), Order::LaunchDeferred);
        app.config.debug.adapters.insert("gdb".into(), AdapterOverride { command: Some(vec!["sh".into()]), ..Default::default() });
        write_run_toml(&app, &DEMO.replace("\"fake\"", "\"gdb\""));
        let (fake, _) = running(&mut app, &mut fakes).await;
        (app, dir, fakes, fake)
    }

    fn not_started(app: &App) -> usize {
        texts(app).iter().filter(|t| *t == NOT_STARTED_TEXT).count()
    }

    fn proven(app: &App) -> bool {
        !app.debug.session.as_ref().unwrap().start_unproven
    }

    /// Every message the fake sent before this call has been handled: the Console line comes after it in the App's queue.
    async fn settle(app: &mut App, fake: &FakeAdapter) {
        fake.event("output", json!({"category": "console", "output": "settled\n"}));
        console_until(app, |a| console(a).iter().any(|t| t == "settled")).await;
    }

    fn empty() -> Value {
        json!({"threads": []})
    }

    #[tokio::test]
    async fn two_empty_answers_mean_the_program_did_not_start() {
        let (mut app, dir, _fakes, mut fake) = gdb_running("start-two-empty").await;
        let first = fake.recv("threads").await;
        fake.respond(&first, empty());
        handle_next(&mut app, |m| matches!(m, AppMsg::Dap(_))).await;
        let second = fake.recv("threads").await;
        fake.respond(&second, empty());
        dap_until(&mut app, proven).await;
        assert_eq!(last(&app), (Level::Warn, NOT_STARTED_TEXT.to_string()));
        assert_eq!(not_started(&app), 1);
        assert!(app.debug.active());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn the_process_event_after_an_empty_answer_proves_the_start() {
        let (mut app, dir, _fakes, mut fake) = gdb_running("start-process-late").await;
        let first = fake.recv("threads").await;
        fake.respond(&first, empty());
        handle_next(&mut app, |m| matches!(m, AppMsg::Dap(_))).await;
        let second = fake.recv("threads").await;
        let early = app.debug.session.as_ref().unwrap().early.clone();
        fake.event("process", json!({"name": "/p/demo", "systemProcessId": 42}));
        fake.respond(&second, empty());
        settle(&mut app, &fake).await;
        assert!(proven(&app));
        assert_eq!(not_started(&app), 0);
        let live = app.debug.session.as_ref().unwrap();
        assert!(!live.told_unplaced);
        assert_eq!(live.early, early);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn an_exit_after_an_empty_answer_proves_the_start() {
        let (mut app, dir, _fakes, mut fake) = gdb_running("start-exit-late").await;
        let first = fake.recv("threads").await;
        fake.respond(&first, empty());
        handle_next(&mut app, |m| matches!(m, AppMsg::Dap(_))).await;
        let second = fake.recv("threads").await;
        fake.event("exited", json!({"exitCode": 0}));
        fake.respond(&second, empty());
        settle(&mut app, &fake).await;
        assert!(proven(&app));
        assert_eq!(not_started(&app), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The first request after `ctrl_f2` is the stop's, not a `threads`.
    async fn next_request_is_not_threads(fake: &mut FakeAdapter) {
        loop {
            let m = fake.next().await;
            if m["type"] == "request" {
                assert_ne!(m["command"], "threads", "{m}");
                return;
            }
        }
    }

    #[tokio::test]
    async fn the_process_event_before_the_answer_ends_the_check() {
        let (mut app, dir, _fakes, mut fake) = gdb_running("start-process-early").await;
        let first = fake.recv("threads").await;
        fake.event("process", json!({"name": "/p/demo", "systemProcessId": 42}));
        fake.respond(&first, empty());
        settle(&mut app, &fake).await;
        assert!(proven(&app));
        ctrl_f2(&mut app);
        next_request_is_not_threads(&mut fake).await;
        assert_eq!(not_started(&app), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_thread_in_the_answer_ends_the_check() {
        let (mut app, dir, _fakes, mut fake) = gdb_running("start-thread").await;
        let first = fake.recv("threads").await;
        fake.respond(&first, json!({"threads": [{"id": 1, "name": "demo"}]}));
        dap_until(&mut app, proven).await;
        ctrl_f2(&mut app);
        next_request_is_not_threads(&mut fake).await;
        assert_eq!(not_started(&app), 0);
        assert_eq!(app.debug_panel.thread(), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_stop_or_an_exit_ends_the_check() {
        for (n, body) in [
            ("stop", DapBody::Stopped { epoch: 1, event: StoppedEvent { reason: "breakpoint".into(), ..Default::default() } }),
            ("exit", DapBody::Exited(0)),
        ] {
            let (mut app, dir, _fakes, _fake) = gdb_running(&format!("start-seen-{n}")).await;
            inject(&mut app, body);
            assert!(proven(&app), "{n}");
            let tag = DapTag { epoch: epoch_of(&app), kind: TagKind::StartCheck { confirm: true } };
            inject(&mut app, DapBody::Response { tag, result: Ok(empty()) });
            assert_eq!(not_started(&app), 0, "{n}");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[tokio::test]
    async fn a_user_stop_raises_no_start_toast() {
        // Before the first answer.
        let (mut app, dir, _fakes, mut fake) = gdb_running("start-user-stop-1").await;
        app.debug.session.as_mut().unwrap().stop_requested = true;
        let first = fake.recv("threads").await;
        fake.respond(&first, empty());
        dap_until(&mut app, proven).await;
        assert_eq!(not_started(&app), 0);
        let _ = std::fs::remove_dir_all(&dir);
        // Between the two.
        let (mut app, dir, _fakes, mut fake) = gdb_running("start-user-stop-2").await;
        let first = fake.recv("threads").await;
        fake.respond(&first, empty());
        handle_next(&mut app, |m| matches!(m, AppMsg::Dap(_))).await;
        let second = fake.recv("threads").await;
        ctrl_f2(&mut app);
        fake.respond(&second, empty());
        dap_until(&mut app, proven).await;
        assert_eq!(not_started(&app), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_session_past_running_raises_no_start_toast() {
        let (mut app, dir, _fakes, _fake) = gdb_running("start-past-running").await;
        inject(&mut app, DapBody::Phase(Phase::Stopping));
        let tag = DapTag { epoch: epoch_of(&app), kind: TagKind::StartCheck { confirm: true } };
        inject(&mut app, DapBody::Response { tag, result: Ok(empty()) });
        assert!(proven(&app));
        assert_eq!(not_started(&app), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_failed_start_check_is_silent() {
        let (mut app, dir, _fakes, mut fake) = gdb_running("start-failed").await;
        let first = fake.recv("threads").await;
        fake.respond_error(&first, "boom");
        dap_until(&mut app, proven).await;
        assert!(texts(&app).iter().all(|t| !t.contains("threads") && !t.contains("boom")), "{:?}", texts(&app));
        assert_eq!(not_started(&app), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn other_adapters_get_no_start_check() {
        let (mut app, dir, mut fakes) = setup("start-no-check", Order::LaunchDeferred);
        let (mut fake, _) = running(&mut app, &mut fakes).await;
        assert!(proven(&app));
        ctrl_f2(&mut app);
        next_request_is_not_threads(&mut fake).await;
        let _ = std::fs::remove_dir_all(&dir);
        let (mut app, dir, mut fakes) = setup("start-no-cwd-check", Order::LaunchDeferred);
        write_run_toml(&app, &DEMO.replace("demo\" }", "demo\", cwd = \"/nonexistent-jetl\" }"));
        let _ = running(&mut app, &mut fakes).await;
        assert!(texts(&app).iter().all(|t| !t.contains("Working directory not found")), "{:?}", texts(&app));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn gdb_cd_fails_on_what_gdb_cannot_enter() {
        let (_app, dir) = test_app("start-cd-table");
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("f"), "x").unwrap();
        let root = dir.as_path();
        let abs_missing = root.join("nodir").to_string_lossy().into_owned();
        let abs_sub = root.join("sub").to_string_lossy().into_owned();
        for (cwd, want) in [
            ("nodir", true),
            (abs_missing.as_str(), true),
            ("f", true),
            ("sub", false),
            (abs_sub.as_str(), false),
            ("~", false),
            ("~/nodir", false),
            (".", false),
        ] {
            assert_eq!(gdb_cd_fails(cwd, root), want, "{cwd:?}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_missing_cwd_warns_and_the_start_goes_on() {
        let (mut app, dir) = test_app("start-missing-cwd");
        let mut fakes = with_fake_adapters(&mut app, caps(), Order::LaunchDeferred);
        app.config.debug.adapters.insert("gdb".into(), AdapterOverride { command: Some(vec!["sh".into()]), ..Default::default() });
        let toml = DEMO.replace("\"fake\"", "\"gdb\"").replace("demo\" }", "demo\", cwd = \"${workspaceFolder}/nodir\" }");
        write_run_toml(&app, &toml);
        let mut fake = start(&mut app, &mut fakes).await;
        let want = format!("Working directory not found: {}/nodir", app.workspace.root.display());
        assert!(texts(&app).contains(&want), "{:?}", texts(&app));
        let n = app.notifications.iter().find(|n| n.text == want).unwrap();
        assert_eq!(n.level, Level::Warn);
        assert_eq!(fake.recv("launch").await["arguments"]["cwd"], json!(format!("{}/nodir", app.workspace.root.display())));
        assert!(app.debug.session.is_some());
        let _ = std::fs::remove_dir_all(&dir);
        // A cwd that exists says nothing.
        let (mut app, dir) = test_app("start-present-cwd");
        let mut fakes = with_fake_adapters(&mut app, caps(), Order::LaunchDeferred);
        app.config.debug.adapters.insert("gdb".into(), AdapterOverride { command: Some(vec!["sh".into()]), ..Default::default() });
        let toml = DEMO.replace("\"fake\"", "\"gdb\"").replace("demo\" }", "demo\", cwd = \"${workspaceFolder}\" }");
        write_run_toml(&app, &toml);
        let _fake = start(&mut app, &mut fakes).await;
        assert!(texts(&app).iter().all(|t| !t.contains("Working directory not found")), "{:?}", texts(&app));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// gdb 18.1 answers a `launch` it cannot run with `success: false`: the Error shows, the session ends, and the
    /// did-not-start check (gdb 17.2's) is never asked.
    #[tokio::test]
    async fn gdb_18_answers_a_bad_launch_with_an_error_and_no_start_toast() {
        for (name, nodir) in [("gdb18-missing-program", false), ("gdb18-missing-cwd", true)] {
            let (mut app, dir) = test_app(name);
            let mut fakes = with_fake_adapters(&mut app, caps(), Order::LaunchDeferred);
            app.config.debug.adapters.insert("gdb".into(), AdapterOverride { command: Some(vec!["sh".into()]), ..Default::default() });
            let mut toml = DEMO.replace("\"fake\"", "\"gdb\"");
            if nodir {
                toml = toml.replace("demo\" }", "demo\", cwd = \"${workspaceFolder}/nodir\" }");
            }
            write_run_toml(&app, &toml);
            let root = app.workspace.root.display().to_string();
            let err = format!("{root}/{}: No such file or directory.", if nodir { "nodir" } else { "nope" });
            let mut fake = start(&mut app, &mut fakes).await;
            let launch = fake.recv("launch").await;
            fake.respond_error(&launch, &err);
            cooperate(&mut fake).await;
            within("the session ends", dap_until(&mut app, gone)).await;
            let shown = texts(&app);
            let at = shown.iter().position(|t| *t == err).unwrap_or_else(|| panic!("{name}: no Error in {shown:?}"));
            assert_eq!(app.notifications[at].level, Level::Error, "{name}");
            assert_eq!(not_started(&app), 0, "{name}: {shown:?}");
            assert!(!app.debug.active(), "{name}");
            if nodir {
                let warn = shown.iter().position(|t| *t == format!("Working directory not found: {root}/nodir"));
                assert!(warn.is_some_and(|w| w < at), "{name}: {shown:?}");
            }
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[tokio::test]
    async fn a_user_stop_tells_nothing_of_marks_never_placed() {
        let (mut app, dir, mut fakes) = setup("console-unplaced-user-stop", Order::LaunchEarly);
        let a = six(&mut app);
        toggle(&mut app, &a, 1);
        let _ = running(&mut app, &mut fakes).await;
        answered(&mut app, &a, vec![1], vec![bp(json!({"id": 1, "verified": false, "reason": "pending"}))]);
        app.debug.session.as_mut().unwrap().stop_requested = true;
        inject(&mut app, DapBody::Exited(0));
        assert!(console(&app).is_empty(), "{:?}", console(&app));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn only_a_pending_mark_is_told() {
        let (mut app, dir, mut fakes) = setup("console-unplaced-states", Order::LaunchEarly);
        let a = six(&mut app);
        toggle(&mut app, &a, 1);
        toggle(&mut app, &a, 2);
        let _ = running(&mut app, &mut fakes).await;
        answered(
            &mut app,
            &a,
            vec![1, 2],
            vec![bp(json!({"verified": false, "reason": "failed", "message": "no"})), bp(json!({"id": 3, "verified": true, "line": 3}))],
        );
        // No tick has run, so the adapter has not been told of this mark and no answer reaches it.
        toggle(&mut app, &a, 4);
        assert_eq!(state(&app, &a, 1).state, BpState::Failed);
        assert_eq!(state(&app, &a, 2).state, BpState::Verified);
        assert_eq!(state(&app, &a, 4).state, BpState::Idle);
        let before = console(&app).len();
        inject(&mut app, DapBody::Exited(0));
        assert_eq!(console(&app).len(), before);
        assert!(console(&app).iter().all(|t| !t.contains("not placed")), "{:?}", console(&app));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_not_placed_line_is_a_warning_linked_to_the_users_line() {
        let path = Path::new("/p/a.log");
        let line = not_placed_line(path, 1).unwrap();
        assert_eq!(line.text, "Breakpoint a.log:2 not placed: no code loaded for this line");
        assert_eq!(line.severity, Some(Severity::Warning));
        let link = line.link.unwrap();
        assert_eq!((link.path.as_path(), link.line, &line.text[link.span]), (path, 1, "a.log:2"));
    }

    #[test]
    fn a_breakpoint_line_for_a_hostile_file_name_has_no_control_characters() {
        let path = Path::new("/p/a\nb\u{1b}[31m.rs");
        let mark = BreakpointMark { state: BpState::Failed, ..Default::default() };
        for line in [not_placed_line(path, 1).unwrap(), verdict_line(path, 1, &mark).unwrap()] {
            assert!(!line.text.contains('\n') && !line.text.contains('\u{1b}'), "{:?}", line.text);
            let link = line.link.unwrap();
            let place = breakpoint_place(path, 1);
            assert_eq!(&line.text[link.span], place);
        }
    }

    #[test]
    fn a_shown_value_is_cut_at_the_text_cap() {
        let shown = shown_value(&"x".repeat(5000), 0).unwrap();
        assert_eq!(shown.chars().count(), MAX_TEXT + 1);
        assert!(shown.ends_with('…'));
    }

    #[test]
    fn a_launch_cwd_is_taken_from_the_project_root() {
        let root = Path::new("/r");
        assert_eq!(launch_cwd(&json!({"cwd": "build"}), root), PathBuf::from("/r/build"));
        assert_eq!(launch_cwd(&json!({"cwd": "/abs"}), root), PathBuf::from("/abs"));
        assert_eq!(launch_cwd(&json!({}), root), PathBuf::from("/r"));
    }

    #[test]
    fn early_lines_are_only_the_pair_for_a_start_breakpoint() {
        let path = PathBuf::from("/p/a b/c.c");
        let fresh = || BTreeMap::from([(path.clone(), vec![8usize, 0])]);
        let mut map = fresh();
        let mut take = |text: &str, want: bool, after: Option<Vec<usize>>| {
            assert_eq!(early_gdb_line(text, &mut map), want, "{text:?}");
            assert_eq!(map.get(&path).cloned(), after, "{text:?}");
        };
        take("\u{274c}\u{fe0f} No source file named /p/a b/c.c.\n", true, Some(vec![8, 0]));
        take("Breakpoint 1 (-source /p/a b/c.c -line 9) pending.\n", true, Some(vec![0]));
        take("No source file named /p/a b/c.c.\n", true, Some(vec![0]));
        take("Breakpoint 2 (-source /p/a b/c.c -line 1) pending.\n", true, None);
        take("No source file named /p/a b/c.c.\n", false, None);
        for text in [
            "No source file named /p/other.c.\n",
            "Breakpoint 1 (-source /p/a b/c.c -line 2) pending.\n",
            "Breakpoint 1 (-source /p/a b/c.c -line 0) pending.\n",
            "Breakpoint x (-source /p/a b/c.c -line 9) pending.\n",
            "Breakpoint 1 (-source /p/a b/c.c -line 9) pending.",
            "see No source file named /p/a b/c.c.\n",
            "\u{274c}\u{fe0f} No compiled code for line 9 in file \"/p/a b/c.c\".\n",
            "No source file named /p/a b/c.c.\nmore\n",
            "",
        ] {
            let mut map = fresh();
            assert!(!early_gdb_line(text, &mut map), "{text:?}");
            assert_eq!(map, fresh(), "{text:?}");
        }
    }

    /// gdb's pair for `path`'s 1-based `line`, as two `stdout` events.
    fn gdbs_pair(fake: &FakeAdapter, category: &str, path: &Path, line: usize) {
        output(fake, category, &format!("No source file named {}.\n", path.display()));
        output(fake, category, &format!("Breakpoint 1 (-source {} -line {line}) pending.\n", path.display()));
    }

    #[tokio::test]
    async fn the_pair_of_a_start_breakpoint_stays_out_of_the_console() {
        let (mut app, dir, mut fakes) = setup("console-early", Order::LaunchEarly);
        let a = six(&mut app);
        toggle(&mut app, &a, 1);
        let (fake, _) = running(&mut app, &mut fakes).await;
        gdbs_pair(&fake, "stdout", &a, 2);
        output(&fake, "stdout", "marker\n");
        console_until(&mut app, |x| console(x).contains(&"marker".to_string())).await;
        assert_eq!(console(&app), ["marker"]);
        gdbs_pair(&fake, "stdout", &a, 2);
        output(&fake, "stdout", "marker2\n");
        console_until(&mut app, |x| console(x).contains(&"marker2".to_string())).await;
        let p = a.display();
        assert_eq!(
            console(&app),
            [
                "marker".to_string(),
                format!("No source file named {p}."),
                format!("Breakpoint 1 (-source {p} -line 2) pending."),
                "marker2".into()
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_hidden_early_line_gives_its_charge_back() {
        let (mut app, dir, mut fakes) = setup("console-early-gate-charge", Order::LaunchEarly);
        let a = six(&mut app);
        toggle(&mut app, &a, 1);
        let (fake, _) = running(&mut app, &mut fakes).await;
        gdbs_pair(&fake, "stdout", &a, 2);
        output(&fake, "stdout", "marker\n");
        console_until(&mut app, |x| console(x).contains(&"marker".to_string())).await;
        assert_eq!(console(&app), ["marker"], "the pair was hidden");
        // The Console thread gave back its own charge before it showed the line, and `dap_msg` the pair's.
        let gate = app.debug.session.as_ref().expect("a session").gate.clone();
        assert_eq!(gate.queued(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn gdbs_words_on_another_path_or_channel_are_shown() {
        let (mut app, dir, mut fakes) = setup("console-early-other", Order::LaunchEarly);
        let a = six(&mut app);
        toggle(&mut app, &a, 1);
        let (fake, _) = running(&mut app, &mut fakes).await;
        output(&fake, "stdout", "No source file named /p/other.c.\n");
        gdbs_pair(&fake, "stderr", &a, 2);
        output(&fake, "stdout", "marker\n");
        console_until(&mut app, |x| console(x).contains(&"marker".to_string())).await;
        let p = a.display();
        assert_eq!(
            console(&app),
            [
                "No source file named /p/other.c.".to_string(),
                format!("No source file named {p}."),
                format!("Breakpoint 1 (-source {p} -line 2) pending."),
                "marker".into()
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn the_first_stop_closes_the_gate() {
        for exit in [false, true] {
            let (mut app, dir, mut fakes) = setup(&format!("console-early-gate-{exit}"), Order::LaunchEarly);
            let a = six(&mut app);
            toggle(&mut app, &a, 1);
            let (mut fake, _) = running(&mut app, &mut fakes).await;
            if exit {
                inject(&mut app, DapBody::Exited(0));
            } else {
                stop_at(&mut app, &mut fake, 7, &a, 2).await;
            }
            gdbs_pair(&fake, "stdout", &a, 2);
            output(&fake, "stdout", "marker\n");
            console_until(&mut app, |x| console(x).contains(&"marker".to_string())).await;
            assert_eq!(console(&app).len(), 3, "exit {exit}: {:?}", console(&app));
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn a_verdict_line_names_the_place_and_links_it() {
        let path = Path::new("/p/a.log");
        let mark = |state, adapter_line, message: Option<&str>| BreakpointMark {
            state,
            id: None,
            adapter_line,
            message: message.map(Into::into),
            ..Default::default()
        };
        let moved = verdict_line(path, 1, &mark(BpState::Verified, Some(3), None)).unwrap();
        assert_eq!((moved.text.as_str(), moved.severity), ("Breakpoint a.log:2 moved to line 4", None));
        let link = moved.link.unwrap();
        assert_eq!((link.path.as_path(), link.line, &moved.text[link.span]), (path, 3, "a.log:2"));
        let failed = verdict_line(path, 1, &mark(BpState::Failed, None, None)).unwrap();
        assert_eq!((failed.text.as_str(), failed.severity), ("Breakpoint a.log:2 failed", Some(Severity::Warning)));
        assert_eq!(failed.link.unwrap().line, 1, "a failed one links the user's line");
        assert!(verdict_line(path, 1, &mark(BpState::Verified, None, None)).is_none());
        assert!(verdict_line(path, 1, &mark(BpState::Pending, None, None)).is_none());
        assert!(verdict_line(path, 1, &mark(BpState::Pending, Some(3), None)).is_none(), "a moved mark no longer placed");
        // An adapter's message is escape codes and lines: the verdict is one clean line.
        let noisy = verdict_line(path, 1, &mark(BpState::Failed, None, Some("\x1b[31mno code\x1b[0m\nat line 2"))).unwrap();
        assert_eq!(noisy.text, "Breakpoint a.log:2 failed: no code at line 2");
    }

    // ---- the build step (yman 428) ----

    /// A run.toml whose `demo` has this `build` (TOML array text) and this `launch` body.
    fn build_toml(build: &str, launch: &str) -> String {
        format!(
            "[[configs]]\nname = \"demo\"\ncommand = [\"./demo\"]\n\n[debug.demo]\nadapter = \"fake\"\nbuild = {build}\nlaunch = {{ {launch} }}\n"
        )
    }

    const SLEEPER: &str = r#"["sh", "-c", "echo building; sleep 30 & echo $! > sleeper.pid; wait"]"#;
    const ARTIFACT_LAUNCH: &str = r#"program = "${artifact}""#;

    /// `one.jsonl` in the root: a compact artifact line per executable.
    fn write_artifacts(app: &App, exes: &[&Path]) {
        let lines: Vec<String> = exes
            .iter()
            .map(|e| {
                let name = e.file_name().unwrap().to_string_lossy().into_owned();
                json!({"reason": "compiler-artifact", "target": {"name": name, "kind": ["bin"]}, "profile": {"test": false}, "executable": e})
                    .to_string()
            })
            .collect();
        std::fs::write(app.workspace.root.join("one.jsonl"), lines.join("\n") + "\n").unwrap();
    }

    async fn read_pid(file: &Path) -> u32 {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(pid) = std::fs::read_to_string(file).ok().and_then(|t| t.trim().parse().ok()) {
                return pid;
            }
            assert!(Instant::now() < deadline, "no pid in {}", file.display());
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    fn alive(pid: u32) -> bool {
        std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .is_ok_and(|s| s.rsplit(')').next().is_some_and(|r| !r.trim_start().starts_with('Z')))
    }

    async fn dies(pid: u32) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while alive(pid) {
            if Instant::now() > deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        true
    }

    /// Presses Debug on a build that sleeps; the sleeper's pid, once the build runs.
    async fn building(app: &mut App) -> u32 {
        shift_f9(app);
        console_until(app, |a| a.debug.building.is_some()).await;
        read_pid(&app.workspace.root.join("sleeper.pid")).await
    }

    fn title(app: &App) -> String {
        app.debug_panel.title(app.debug.phase())
    }

    fn dialog_items(app: &App) -> Vec<String> {
        match &app.dialog.as_ref().expect("a dialog").kind {
            crate::ui::dialog::DialogKind::Choice { items, .. } => items.clone(),
            k => panic!("not a choice: {k:?}"),
        }
    }

    fn answer_dialog(app: &mut App, res: crate::ui::dialog::DialogResult) {
        let d = app.dialog.take().expect("a dialog");
        app.finish_dialog(d.id, res);
    }

    /// Two executables in reverse order, a choice dialog open.
    async fn choosing(name: &str) -> (App, PathBuf, UnboundedReceiver<FakeAdapter>, Vec<PathBuf>) {
        let (mut app, dir) = test_app(name);
        let fakes = with_fake_adapters(&mut app, caps(), Order::LaunchDeferred);
        let root = app.workspace.root.clone();
        let exes = vec![root.join("bin/zeta"), root.join("bin/alpha")];
        write_artifacts(&app, &[&exes[0], &exes[1]]);
        write_run_toml(&app, &build_toml(r#"["cat", "one.jsonl"]"#, ARTIFACT_LAUNCH));
        shift_f9(&mut app);
        console_until(&mut app, |a| a.dialog.is_some()).await;
        (app, dir, fakes, exes)
    }

    #[tokio::test]
    async fn a_build_fills_the_artifact_and_launches() {
        let (mut app, dir) = test_app("build-fill");
        let mut fakes = with_fake_adapters(&mut app, caps(), Order::LaunchDeferred);
        let exe = app.workspace.root.join("bin/prog");
        write_artifacts(&app, &[&exe]);
        write_run_toml(&app, &build_toml(r#"["cat", "one.jsonl"]"#, ARTIFACT_LAUNCH));
        shift_f9(&mut app);
        console_until(&mut app, |a| a.debug.building.is_some()).await;
        let before = app.debug_panel.session().expect("the build has a session");
        assert_eq!(title(&app), " Debug: demo · building ");
        console_until(&mut app, |a| a.debug.session.is_some()).await;
        let mut fake = fakes.try_recv().expect("an adapter");
        assert_eq!(fake.recv("launch").await["arguments"]["program"], json!(exe.to_string_lossy()));
        assert_eq!(app.debug_panel.session(), Some(before), "the build's Console is the session's");
        assert_eq!(app.debug.session.as_ref().unwrap().id, before);
        assert_eq!(title(&app), " Debug: demo · starting ");
        // The build's artifact lines are not raw JSON in the Console; the command line is first.
        let lines = console(&app);
        assert_eq!(lines[0], "$ cat one.jsonl");
        assert!(lines.iter().all(|l| !l.contains("reason")), "{lines:?}");
        assert!(texts(&app).contains(&"Building demo".to_string()), "{:?}", texts(&app));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- Debug Test at Caret (yman 474) ----

    #[tokio::test]
    async fn debug_test_at_caret_refuses_other_languages() {
        let (mut app, dir, mut fakes) = setup("dtac-refuse", Order::LaunchDeferred);
        let refuse = |app: &mut App| {
            app.perform(Action::Run(RunAction::DebugTestAtCaret));
            assert_eq!(last(app), (Level::Info, DEBUG_TEST_RUST_ONLY.to_string()));
            assert!(!app.debug.starting());
        };
        refuse(&mut app);
        crate::app::tests::load(&mut app, "notes.txt", "hello\n");
        refuse(&mut app);
        #[cfg(feature = "lang-python")]
        {
            let src = "def test_x():\n    pass\n";
            crate::app::tests::load(&mut app, "t.py", src);
            app.editor.active_buffer_mut().unwrap().view.sels.primary_mut().head = src.find("pass").unwrap();
            refuse(&mut app);
        }
        assert!(fakes.try_recv().is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn ctrl_shift_f9_is_bound_to_debug_test_at_caret() {
        let (app, dir) = test_app("dtac-key");
        let action = Action::Run(RunAction::DebugTestAtCaret);
        assert_eq!(app.keymap.shortcut_for(&action, action.contexts()).as_deref(), Some("Ctrl+Shift+F9"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "lang-rust")]
    #[tokio::test]
    async fn debug_test_at_caret_outside_a_test() {
        let (mut app, dir, mut fakes) = setup("dtac-outside", Order::LaunchDeferred);
        std::fs::write(app.workspace.root.join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
        std::fs::create_dir_all(app.workspace.root.join("src")).unwrap();
        let src = "pub fn add() {}\n\n#[test]\nfn top() {}\n";
        crate::app::tests::load(&mut app, "src/lib.rs", src);
        app.editor.active_buffer_mut().unwrap().view.sels.primary_mut().head = src.find("add").unwrap();
        app.perform(Action::Run(RunAction::DebugTestAtCaret));
        assert_eq!(last(&app), (Level::Info, "No test at the caret".to_string()));
        assert!(!app.debug.starting());
        assert!(fakes.try_recv().is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A Rust file under a Cargo root, the caret at `at` in `src`; the buffer is dirty when `edit`.
    #[cfg(feature = "lang-rust")]
    fn rust_caret(name: &str, src: &str, at: &str, edit: bool) -> (App, PathBuf) {
        let (mut app, dir, _fakes) = setup(name, Order::LaunchDeferred);
        std::fs::write(app.workspace.root.join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
        std::fs::create_dir_all(app.workspace.root.join("src")).unwrap();
        crate::app::tests::load(&mut app, "src/lib.rs", src);
        if edit {
            app.perform(Action::Editor(EditorAction::InsertText("// edit\n".into())));
        }
        let head = app.editor.active_buffer().unwrap().rope().to_string().find(at).unwrap();
        app.editor.active_buffer_mut().unwrap().view.sels.primary_mut().head = head;
        (app, dir)
    }

    #[cfg(feature = "lang-rust")]
    #[tokio::test]
    async fn debug_test_at_caret_names_the_task_by_its_full_path() {
        // A test: `Test <module path>::<test>`; a module: no trailing `::`.
        for (src, at, name) in [
            ("#[cfg(test)]\nmod m {\n    #[test]\n    fn t() {}\n}\n", "fn t", "Test m::t"),
            ("#[cfg(test)]\nmod m {\n    #[test]\n    fn t() {}\n}\n", "mod m", "Test m"),
        ] {
            let (mut app, dir) = rust_caret("dtac-name", src, at, false);
            app.perform(Action::Run(RunAction::DebugTestAtCaret));
            assert!(app.debug.starting(), "{name}: {:?}", texts(&app));
            console_until(&mut app, |a| !a.debug.starting() || a.debug.building.is_some()).await;
            assert!(title(&app).starts_with(&format!(" Debug: {name} ")), "{}: {} {:?}", name, title(&app), texts(&app));
            app.debug.retire();
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[cfg(feature = "lang-rust")]
    #[tokio::test]
    async fn debug_test_at_caret_says_when_it_debugs_the_saved_version() {
        let src = "#[test]\nfn t() {}\n";
        let (mut app, dir) = rust_caret("dtac-dirty", src, "fn t", true);
        app.perform(Action::Run(RunAction::DebugTestAtCaret));
        assert!(app.debug.starting(), "the start goes on after the toast");
        assert!(texts(&app).contains(&"Debugging the saved version of lib.rs".to_string()), "{:?}", texts(&app));
        app.debug.retire();
        let _ = std::fs::remove_dir_all(&dir);
        let (mut app, dir) = rust_caret("dtac-clean", src, "fn t", false);
        app.perform(Action::Run(RunAction::DebugTestAtCaret));
        assert!(app.debug.starting());
        assert!(texts(&app).iter().all(|t| !t.starts_with("Debugging the saved")), "{:?}", texts(&app));
        app.debug.retire();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg_attr(not(feature = "lang-rust"), allow(dead_code))]
    fn fake_job(root: &Path, test: Option<TestStart>) -> Job {
        let mut debug = DebugConfig::default();
        let o = AdapterOverride {
            command: Some(vec!["sh".into()]),
            languages: Some(vec!["rust".into()]),
            launch: None,
            transport: None,
            address: None,
        };
        debug.adapters.insert("fake".into(), o);
        Job {
            root: root.to_path_buf(),
            debug,
            tasks: Vec::new(),
            blocks: BTreeMap::new(),
            selected: None,
            language: None,
            file: None,
            test,
        }
    }

    #[cfg(feature = "lang-rust")]
    #[tokio::test]
    async fn prepare_builds_the_test_of_the_caret() {
        let (mut app, dir) = test_app("dtac-prepare");
        let root = app.workspace.root.clone();
        std::fs::write(root.join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
        std::fs::create_dir_all(root.join("tests")).unwrap();
        write_run_toml(&app, "[[configs\ngarbage\n");
        let src = "#[test]\nfn integration() {}\n";
        crate::app::tests::load(&mut app, "tests/it.rs", src);
        app.editor.active_buffer_mut().unwrap().view.sels.primary_mut().head = src.find("integration").unwrap();
        let (task, test) = app.caret_test("Debug Test at Caret", &["rust"], "x").unwrap();
        let test = test.unwrap();
        let block = DebugBlock { adapter: Some("fake".into()), ..test_block(&test) };
        let p = prepare(fake_job(&root, Some(TestStart { block, task, test }))).unwrap();
        assert_eq!(p.name, "Test integration");
        let build = p.build.as_ref().unwrap();
        assert_eq!(build.argv.join(" "), "cargo test --no-run --message-format=json --test it");
        assert_eq!(build.cwd, root);
        assert_eq!(p.launch["program"], "${artifact}");
        assert_eq!(p.launch["args"], json!(["integration", "--exact", "--nocapture"]));
        assert!(p.test.is_some());
        // The broken run.toml is not read by a test start, and is by any other.
        let err = prepare(fake_job(&root, None)).unwrap_err();
        assert!(err.contains("run.toml"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `one.jsonl` with a test-profile artifact line per executable, in `kinds`.
    fn write_test_artifacts(root: &Path, exes: &[(&Path, &str)]) {
        let lines: Vec<String> = exes
            .iter()
            .map(|(e, kind)| {
                let name = e.file_name().unwrap().to_string_lossy().into_owned();
                json!({"reason": "compiler-artifact", "target": {"name": name, "kind": [kind]}, "profile": {"test": true}, "executable": e})
                    .to_string()
            })
            .collect();
        std::fs::write(root.join("one.jsonl"), lines.join("\n") + "\n").unwrap();
    }

    /// An executable that lists `listed` for `--list`.
    fn lister(root: &Path, name: &str, listed: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = root.join("bin").join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, format!("#!/bin/sh\n[ \"$1\" = --list ] && echo '{listed}: test'\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn test_start(root: &Path) -> TestStart {
        let task = RunTask {
            name: "Test a::b".into(),
            command: crate::run::TaskCommand::Argv(vec!["cargo".into(), "test".into(), "a::b".into()]),
            cwd: None,
            env: BTreeMap::new(),
            args: Vec::new(),
            matcher: None,
            origin: crate::run::Origin::Detected,
        };
        let test = RustTest { dir: root.to_path_buf(), target: Vec::new(), filter: "a::b".into(), exact: true, in_src: true };
        let block = DebugBlock { adapter: Some("fake".into()), build: Some(vec!["cat".into(), "one.jsonl".into()]), ..test_block(&test) };
        TestStart { task, block, test }
    }

    #[tokio::test]
    async fn a_test_start_launches_the_executable_that_lists_it() {
        let (mut app, dir) = test_app("dtac-launch");
        let mut fakes = with_fake_adapters(&mut app, caps(), Order::LaunchDeferred);
        let root = app.workspace.root.clone();
        let (holds, other) = (lister(&root, "lib_t", "a::b"), lister(&root, "main_t", "other"));
        write_test_artifacts(&root, &[(&holds, "lib"), (&other, "bin")]);
        app.debug_start_with(Some(test_start(&root)));
        console_until(&mut app, |a| a.debug.session.is_some()).await;
        let mut fake = fakes.try_recv().expect("an adapter");
        let launch = fake.recv("launch").await;
        assert_eq!(launch["arguments"]["program"], json!(holds.to_string_lossy()));
        assert_eq!(launch["arguments"]["args"], json!(["a::b", "--exact", "--nocapture"]));
        assert!(console(&app).contains(&"Looking for a::b in 2 test executables".to_string()), "{:?}", console(&app));
        app.debug.retire();

        // No executable lists it: refused, nothing connects.
        let (mut app, dir2) = test_app("dtac-none");
        let mut fakes = with_fake_adapters(&mut app, caps(), Order::LaunchDeferred);
        let root = app.workspace.root.clone();
        let (a, b) = (lister(&root, "lib_t", "other"), lister(&root, "main_t", "other"));
        write_test_artifacts(&root, &[(&a, "lib"), (&b, "bin")]);
        app.debug_start_with(Some(test_start(&root)));
        console_until(&mut app, |a| !a.debug.starting()).await;
        assert!(fakes.try_recv().is_err());
        assert_eq!(last(&app), (Level::Warn, "Cannot debug 'Test a::b': no test executable of its build lists a::b".to_string()));
        assert_eq!(title(&app), " Debug: Test a::b · not started ");

        // One executable, listing another test: refused too, with the note.
        let (mut app, dir4) = test_app("dtac-single-none");
        let mut fakes = with_fake_adapters(&mut app, caps(), Order::LaunchDeferred);
        let root = app.workspace.root.clone();
        let a = lister(&root, "lib_t", "other");
        write_test_artifacts(&root, &[(&a, "lib")]);
        app.debug_start_with(Some(test_start(&root)));
        console_until(&mut app, |a| !a.debug.starting()).await;
        assert!(fakes.try_recv().is_err());
        assert_eq!(last(&app), (Level::Warn, "Cannot debug 'Test a::b': no test executable of its build lists a::b".to_string()));
        assert_eq!(title(&app), " Debug: Test a::b · not started ");
        assert!(console(&app).contains(&"Looking for a::b in 1 test executable".to_string()), "{:?}", console(&app));

        // One executable that lists it: launched.
        let (mut app, dir5) = test_app("dtac-single-yes");
        let mut fakes = with_fake_adapters(&mut app, caps(), Order::LaunchDeferred);
        let root = app.workspace.root.clone();
        let a = lister(&root, "lib_t", "a::b");
        write_test_artifacts(&root, &[(&a, "lib")]);
        app.debug_start_with(Some(test_start(&root)));
        console_until(&mut app, |a| a.debug.session.is_some()).await;
        let mut fake = fakes.try_recv().expect("an adapter");
        let launch = fake.recv("launch").await;
        assert_eq!(launch["arguments"]["program"], json!(a.to_string_lossy()));
        app.debug.retire();

        // Both list it: the choice dialog.
        let (mut app, dir3) = test_app("dtac-both");
        let _fakes = with_fake_adapters(&mut app, caps(), Order::LaunchDeferred);
        let root = app.workspace.root.clone();
        let (a, b) = (lister(&root, "lib_t", "a::b"), lister(&root, "main_t", "a::b"));
        write_test_artifacts(&root, &[(&a, "lib"), (&b, "bin")]);
        app.debug_start_with(Some(test_start(&root)));
        console_until(&mut app, |a| a.dialog.is_some()).await;
        assert_eq!(dialog_items(&app).len(), 2);
        for d in [dir, dir2, dir3, dir4, dir5] {
            let _ = std::fs::remove_dir_all(&d);
        }
    }

    #[tokio::test]
    async fn a_failed_build_starts_nothing() {
        for layout in ["shown", "hidden", "covered"] {
            let (mut app, dir) = test_app(&format!("build-failed-{layout}"));
            let mut fakes = with_fake_adapters(&mut app, caps(), Order::LaunchDeferred);
            match layout {
                "hidden" => app.debug.window_shown = true,
                "covered" => {
                    app.debug.window_shown = true;
                    app.layout.show(ToolWindowId::Debug);
                    app.layout.toggle_maximize(ToolWindowId::Project);
                }
                _ => {}
            }
            write_run_toml(&app, &build_toml(r#"["sh", "-c", "echo broken; exit 3"]"#, ARTIFACT_LAUNCH));
            shift_f9(&mut app);
            console_until(&mut app, |a| !a.debug.starting()).await;
            assert!(fakes.try_recv().is_err(), "{layout}: an adapter was connected");
            assert_eq!(last(&app), (Level::Warn, "Build of 'demo' failed with exit code 3".to_string()), "{layout}");
            assert!(!app.debug.starting() && !app.debug.active() && app.debug.building.is_none(), "{layout}");
            assert_eq!(title(&app), " Debug: demo · build failed ", "{layout}");
            let lines = console(&app);
            assert_eq!(lines, ["$ sh -c 'echo broken; exit 3'", "broken", "Build of 'demo' failed with exit code 3"], "{layout}");
            let failure = app.debug_panel.severities().last().copied().flatten();
            assert_eq!(failure, Some(Severity::Error), "{layout}");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[tokio::test]
    async fn a_killed_build_says_the_signal() {
        let (level, toast) = refused("build-signal", &build_toml(r#"["sh", "-c", "kill -9 $$"]"#, ARTIFACT_LAUNCH), |_| {}).await;
        assert_eq!((level, toast.as_str()), (Level::Warn, "Build of 'demo' was killed by signal 9"));
    }

    #[tokio::test]
    async fn a_missing_build_program_and_cwd_are_reported() {
        let missing = refused("build-missing", &build_toml(r#"["nonexistent-xyz"]"#, ARTIFACT_LAUNCH), |_| {}).await;
        assert_eq!(missing.0, Level::Warn);
        assert!(missing.1.starts_with("Cannot build 'demo': cannot run nonexistent-xyz: "), "{}", missing.1);
        let text = build_toml(r#"["true"]"#, ARTIFACT_LAUNCH).replace("command = [\"./demo\"]", "command = [\"./demo\"]\ncwd = \"nodir\"");
        let (mut app, dir) = test_app("build-no-dir");
        let root = app.workspace.root.clone();
        let mut fakes = with_fake_adapters(&mut app, caps(), Order::LaunchDeferred);
        write_run_toml(&app, &text);
        shift_f9(&mut app);
        dap_until(&mut app, |a| !a.debug.starting()).await;
        assert!(fakes.try_recv().is_err());
        assert_eq!(last(&app), (Level::Warn, format!("Cannot build 'demo': {} is not a directory", root.join("nodir").display())));
        assert_eq!(title(&app), " Debug: demo · build failed ");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_build_naming_no_executable_is_a_refusal() {
        let exact =
            "Cannot debug 'demo': its build named no executable, so ${artifact} has no value. A Cargo build needs --message-format=json";
        let (mut app, dir) = test_app("build-none");
        let mut fakes = with_fake_adapters(&mut app, caps(), Order::LaunchDeferred);
        write_run_toml(&app, &build_toml(r#"["true"]"#, ARTIFACT_LAUNCH));
        shift_f9(&mut app);
        console_until(&mut app, |a| !a.debug.starting()).await;
        assert!(fakes.try_recv().is_err());
        assert_eq!(last(&app), (Level::Warn, exact.to_string()));
        assert_eq!(title(&app), " Debug: demo · not started ");
        // A build that already asks for the JSON stream has no flag to add: it made no executable (a library-only crate).
        let none = "Cannot debug 'demo': its build named no executable, so ${artifact} has no value";
        for build in [
            r#"["true", "--message-format=json"]"#,
            r#"["true", "--message-format=json-render-diagnostics"]"#,
            r#"["true", "--message-format", "json"]"#,
        ] {
            write_run_toml(&app, &build_toml(build, ARTIFACT_LAUNCH));
            shift_f9(&mut app);
            console_until(&mut app, |a| !a.debug.starting()).await;
            assert_eq!(last(&app), (Level::Warn, none.to_string()), "{build}");
            assert_eq!(title(&app), " Debug: demo · not started ", "{build}");
        }
        // The same build without `${artifact}` launches.
        write_run_toml(&app, &build_toml(r#"["true"]"#, r#"program = "/p/x""#));
        let mut fake = start(&mut app, &mut fakes).await;
        assert_eq!(fake.recv("launch").await["arguments"]["program"], "/p/x");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn several_executables_ask_and_the_choice_launches() {
        let (mut app, dir, mut fakes, exes) = choosing("build-choice").await;
        assert_eq!(dialog_items(&app), ["alpha (bin) bin/alpha", "zeta (bin) bin/zeta"], "sorted by path, relative to the root");
        let d = app.dialog.as_ref().unwrap();
        assert_eq!((d.title.as_str(), d.message.as_str()), ("Debug", "The build made 2 executables. Which one?"));
        assert!(app.debug.starting(), "the start waits for the answer");
        assert_eq!(title(&app), " Debug: demo · choosing an executable ", "the build is over");
        answer_dialog(&mut app, crate::ui::dialog::DialogResult::Choice(1));
        dap_until(&mut app, |a| a.debug.session.is_some()).await;
        let mut fake = fakes.try_recv().expect("an adapter");
        assert_eq!(fake.recv("launch").await["arguments"]["program"], json!(exes[0].to_string_lossy()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn cancelling_the_choice_starts_and_stops_nothing() {
        let (mut app, dir, mut fakes, _) = choosing("build-choice-cancel").await;
        app.run.fake_running("task");
        answer_dialog(&mut app, crate::ui::dialog::DialogResult::Cancel);
        assert!(fakes.try_recv().is_err());
        assert!(!app.debug.starting() && app.debug.choice.is_none() && !app.debug.active());
        assert!(app.run.running() && !app.run.stop_requested(), "the Run task stays");
        assert_eq!(last(&app), (Level::Info, "Debug start cancelled".to_string()));
        assert_eq!(title(&app), " Debug: demo · not started ");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn the_choice_waits_for_an_open_dialog() {
        let (mut app, dir) = test_app("build-choice-waits");
        let _fakes = with_fake_adapters(&mut app, caps(), Order::LaunchDeferred);
        let root = app.workspace.root.clone();
        write_artifacts(&app, &[&root.join("a"), &root.join("b")]);
        write_run_toml(&app, &build_toml(r#"["cat", "one.jsonl"]"#, ARTIFACT_LAUNCH));
        app.dialog = Some(crate::ui::dialog::Dialog::info("Other", "text"));
        app.perform(Action::Debug(DebugAction::Start));
        console_until(&mut app, |a| a.debug.choice.is_some()).await;
        assert_eq!(app.dialog.as_ref().unwrap().id, DialogId::Info, "the open dialog keeps its place");
        app.on_tick();
        assert_eq!(app.dialog.as_ref().unwrap().id, DialogId::Info);
        app.dialog = None;
        app.on_tick();
        assert!(matches!(app.dialog.as_ref().map(|d| d.id.clone()), Some(DialogId::DebugArtifact { .. })));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_stale_choice_is_dropped() {
        let (mut app, dir, mut fakes, _) = choosing("build-choice-stale").await;
        let old = app.debug.seq;
        app.dialog = None;
        app.perform(Action::Debug(DebugAction::Start));
        console_until(&mut app, |a| a.dialog.is_some()).await;
        assert_eq!(app.debug.seq, old + 1);
        app.debug_artifact_chosen(old, Some(0));
        assert!(fakes.try_recv().is_err(), "an old answer launched");
        assert!(app.debug.choice.is_some() && app.debug.starting(), "the new start's choice is still waiting");
        answer_dialog(&mut app, crate::ui::dialog::DialogResult::Choice(0));
        dap_until(&mut app, |a| a.debug.session.is_some()).await;
        assert!(fakes.try_recv().is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn ctrl_f2_kills_the_build_not_the_run_task() {
        let (mut app, dir) = test_app("build-ctrl-f2");
        let mut fakes = with_fake_adapters(&mut app, caps(), Order::LaunchDeferred);
        write_run_toml(&app, &build_toml(SLEEPER, ARTIFACT_LAUNCH));
        let sleeper = building(&mut app).await;
        assert!(alive(sleeper));
        app.run.fake_running("task");
        ctrl_f2(&mut app);
        assert!(!app.debug.starting() && app.debug.building.is_none());
        assert!(dies(sleeper).await, "the build's process group survived");
        assert!(app.run.running() && !app.run.stop_requested(), "Ctrl+F2 went to the Run task");
        assert_eq!(last(&app), (Level::Info, "Debug start cancelled".to_string()));
        assert_eq!(title(&app), " Debug: demo · not started ");
        // The build's end arrives late and changes nothing.
        handle_next(&mut app, |m| matches!(m, AppMsg::DebugBuilt { .. })).await;
        assert!(fakes.try_recv().is_err() && !app.debug.active());
        assert_eq!(title(&app), " Debug: demo · not started ");
        assert!(console(&app).iter().all(|l| !l.contains("failed")), "{:?}", console(&app));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn the_stop_button_cancels_a_build() {
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
        let (mut app, dir) = test_app("build-stop-button");
        let _fakes = with_fake_adapters(&mut app, caps(), Order::LaunchDeferred);
        write_run_toml(&app, &build_toml(SLEEPER, ARTIFACT_LAUNCH));
        let sleeper = building(&mut app).await;
        assert!(app.layout.is_visible(ToolWindowId::Debug));
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 40)).unwrap();
        term.draw(|f| crate::ui::render(&mut app, f)).unwrap();
        let r = app.debug_panel.hit_rect("Stop").expect("the Stop button is drawn");
        let click = |kind| MouseEvent { kind, column: r.x, row: r.y, modifiers: KeyModifiers::NONE };
        app.handle_mouse(click(MouseEventKind::Down(MouseButton::Left)));
        app.handle_mouse(click(MouseEventKind::Up(MouseButton::Left)));
        assert!(!app.debug.starting() && app.debug.building.is_none());
        assert!(dies(sleeper).await, "the build's process group survived");
        assert_eq!(last(&app), (Level::Info, "Debug start cancelled".to_string()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_start_during_a_build_replaces_it() {
        let (mut app, dir) = test_app("build-replace");
        let mut fakes = with_fake_adapters(&mut app, caps(), Order::LaunchDeferred);
        write_run_toml(&app, &build_toml(SLEEPER, ARTIFACT_LAUNCH));
        let sleeper = building(&mut app).await;
        let first = app.debug_panel.session().unwrap();
        let exe = app.workspace.root.join("bin/second");
        write_artifacts(&app, &[&exe]);
        write_run_toml(&app, &build_toml(r#"["cat", "one.jsonl"]"#, ARTIFACT_LAUNCH));
        shift_f9(&mut app);
        console_until(&mut app, |a| a.debug.session.is_some()).await;
        assert!(dies(sleeper).await, "the first build survived");
        let mut fake = fakes.try_recv().expect("an adapter");
        assert!(fakes.try_recv().is_err(), "exactly one adapter");
        assert_eq!(fake.recv("launch").await["arguments"]["program"], json!(exe.to_string_lossy()));
        assert!(console(&app).iter().all(|l| !l.contains("building")), "{:?}", console(&app));
        let (generation, n) = (app.workspace.generation, console(&app).len());
        app.debug_output(generation, first, vec![RunLine::plain("late from the first build")]);
        assert_eq!(console(&app).len(), n);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_stale_built_is_dropped() {
        let (mut app, dir) = test_app("build-stale-built");
        let _fakes = with_fake_adapters(&mut app, caps(), Order::LaunchDeferred);
        write_run_toml(&app, &build_toml(SLEEPER, ARTIFACT_LAUNCH));
        let _sleeper = building(&mut app).await;
        let (generation, seq) = (app.workspace.generation, app.debug.seq);
        let n = console(&app).len();
        for (g, q) in [(generation, seq - 1), (generation - 1, seq)] {
            app.debug_built(g, q, RunEnd::Code(1), Vec::new());
            assert!(app.debug.building.is_some() && app.debug.starting(), "generation {g}, seq {q}");
            assert_eq!(console(&app).len(), n);
            assert_eq!(title(&app), " Debug: demo · building ");
        }
        app.debug.building = None;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_root_switch_kills_the_build() {
        let (mut app, dir) = test_app("build-root-switch");
        let _fakes = with_fake_adapters(&mut app, caps(), Order::LaunchDeferred);
        write_run_toml(&app, &build_toml(SLEEPER, ARTIFACT_LAUNCH));
        let sleeper = building(&mut app).await;
        let other = dir.join("other");
        std::fs::create_dir_all(&other).unwrap();
        app.do_switch_root(std::fs::canonicalize(&other).unwrap());
        assert!(dies(sleeper).await, "the build survived the root switch");
        assert!(app.debug.building.is_none() && !app.debug.starting());
        assert_eq!(app.debug_panel.session(), None);
        // An open artifact dialog belongs to the old root.
        let (mut app, dir2, _fakes, _) = choosing("build-root-switch-dialog").await;
        let other = dir2.join("other");
        std::fs::create_dir_all(&other).unwrap();
        app.do_switch_root(std::fs::canonicalize(&other).unwrap());
        assert!(app.dialog.is_none() && app.debug.choice.is_none());
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&dir2);
    }

    #[tokio::test]
    async fn quitting_kills_the_build() {
        let (mut app, dir) = test_app("build-quit");
        let _fakes = with_fake_adapters(&mut app, caps(), Order::LaunchDeferred);
        write_run_toml(&app, &build_toml(SLEEPER, ARTIFACT_LAUNCH));
        let sleeper = building(&mut app).await;
        app.debug_finish().await;
        assert!(dies(sleeper).await, "the build survived the quit");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_line_break_in_the_artifact_path_is_refused() {
        let (mut app, dir) = test_app("build-newline");
        let mut fakes = with_fake_adapters(&mut app, caps(), Order::LaunchDeferred);
        let refusal = "Cannot debug 'demo': line break in the path of its executable";
        // Whichever string of `launch` the path reaches, and either kind of line break.
        for (path, launch) in [
            ("/tmp/a\nshell touch x", ARTIFACT_LAUNCH),
            ("/tmp/a\rshell touch x", ARTIFACT_LAUNCH),
            ("/tmp/a\nshell touch x", r#"program = "x", cwd = "${artifact}""#),
            ("/tmp/a\nshell touch x", r#"program = "x", args = ["${artifact}"]"#),
        ] {
            write_artifacts(&app, &[Path::new(path)]);
            write_run_toml(&app, &build_toml(r#"["cat", "one.jsonl"]"#, launch));
            shift_f9(&mut app);
            console_until(&mut app, |a| !a.debug.starting()).await;
            assert!(fakes.try_recv().is_err(), "{path:?} in {launch}: an adapter started");
            assert!(!app.debug.active(), "{path:?} in {launch}");
            assert_eq!(last(&app), (Level::Warn, refusal.to_string()), "{path:?} in {launch}");
            assert_eq!(title(&app), " Debug: demo · not started ", "{path:?} in {launch}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn an_adapter_that_cannot_start_after_a_build_is_not_started() {
        let (mut app, dir) = test_app("build-cannot-start");
        let _fakes = with_fake_adapters(&mut app, caps(), Order::LaunchDeferred);
        app.debug.connector = Connector::Fake(Box::new(|| Err(std::io::Error::other("boom"))));
        write_run_toml(&app, &build_toml(r#"["echo", "built"]"#, r#"program = "/p/x""#));
        shift_f9(&mut app);
        console_until(&mut app, |a| !a.debug.starting()).await;
        assert_eq!(last(&app), (Level::Error, "Debug adapter 'fake' could not start: boom".to_string()));
        assert!(!app.debug.active());
        assert_eq!(console(&app), ["$ echo built", "built"], "the build's Console stays");
        assert_eq!(title(&app), " Debug: demo · not started ", "the program never ran");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn prepare_gives_a_detected_cargo_config_the_default() {
        use crate::run::{Origin, TaskCommand};
        let dir = std::env::temp_dir().join(format!("jetl-test-prepare-cargo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".jetl")).unwrap();
        std::fs::write(dir.join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
        std::fs::write(dir.join("Makefile"), "all:\n").unwrap();
        let mut debug = DebugConfig::default();
        let o = AdapterOverride {
            command: Some(vec!["sh".into()]),
            languages: Some(vec!["rust".into()]),
            launch: None,
            transport: None,
            address: None,
        };
        debug.adapters.insert("fake".into(), o);
        let job = |selected: Option<&str>, blocks: BTreeMap<String, DebugBlock>, tasks: Vec<RunTask>| Job {
            root: dir.clone(),
            debug: debug.clone(),
            tasks,
            blocks,
            selected: selected.map(String::from),
            language: None,
            file: None,
            test: None,
        };
        let argv = |p: &Prepared| p.build.as_ref().map(|b| b.argv.join(" "));
        let none = prepare(job(None, BTreeMap::new(), Vec::new())).unwrap();
        assert_eq!(none.name, "cargo build");
        assert_eq!(argv(&none).as_deref(), Some("cargo build --message-format=json"));
        assert_eq!(none.launch["program"], "${artifact}");
        assert_eq!(none.build.as_ref().unwrap().cwd, dir);
        let test = prepare(job(Some("cargo test"), BTreeMap::new(), Vec::new())).unwrap();
        assert_eq!(argv(&test).as_deref(), Some("cargo test --no-run --message-format=json"));
        let run = prepare(job(Some("cargo run"), BTreeMap::new(), Vec::new())).unwrap();
        assert_eq!(argv(&run).as_deref(), Some("cargo build --message-format=json"));
        // A written block wins, whatever the order of the tasks.
        let written = DebugBlock {
            adapter: Some("fake".into()),
            language: Some("rust".into()),
            build: None,
            launch: json!({"program": "/p/mine"}),
            ..DebugBlock::default()
        };
        let blocks = BTreeMap::from([("cargo run".to_string(), written)]);
        let wins = prepare(job(None, blocks.clone(), Vec::new())).unwrap();
        assert_eq!((wins.name.as_str(), wins.launch["program"].as_str(), argv(&wins)), ("cargo run", Some("/p/mine"), None));
        let selected = prepare(job(Some("cargo run"), blocks, Vec::new())).unwrap();
        assert_eq!(argv(&selected), None);
        // Neither a task that is not Cargo nor a written Cargo task has a default.
        let make = prepare(job(Some("make"), BTreeMap::new(), Vec::new())).unwrap_err();
        assert_eq!(make, "Configuration 'make' has no [debug.\"make\"] table in .jetl/run.toml");
        let task = RunTask {
            name: "cargo build".into(),
            command: TaskCommand::Argv(vec!["cargo".into(), "build".into()]),
            cwd: None,
            env: BTreeMap::new(),
            args: Vec::new(),
            matcher: None,
            origin: Origin::Config,
        };
        let configured = prepare(job(Some("cargo build"), BTreeMap::new(), vec![task])).unwrap_err();
        assert_eq!(configured, "Configuration 'cargo build' has no [debug.\"cargo build\"] table in .jetl/run.toml");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn the_first_start_with_a_build_shows_the_window() {
        let (mut app, dir) = test_app("build-window");
        let _fakes = with_fake_adapters(&mut app, caps(), Order::LaunchDeferred);
        app.focus.set(PanelId::Editor);
        assert!(!app.layout.is_visible(ToolWindowId::Debug));
        write_run_toml(&app, &build_toml(SLEEPER, ARTIFACT_LAUNCH));
        let _sleeper = building(&mut app).await;
        assert!(app.layout.is_visible(ToolWindowId::Debug));
        assert!(app.focus.is(PanelId::Editor), "the window takes no focus");
        ctrl_f2(&mut app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // Threads and frames.

    const TWELVE: &str = "l0\nl1\nl2\nl3\nl4\nl5\nl6\nl7\nl8\nl9\nl10\nl11\n";

    /// Gives the Debug window focus on its Frames tab.
    fn in_frames(app: &mut App) {
        app.focus.set(PanelId::Debug);
        app.debug_panel.set_tab(DebugTab::Frames);
    }

    fn caret(app: &App) -> usize {
        app.editor.active_buffer().unwrap().cursor_line_col().0
    }

    fn selected(app: &App) -> Option<(PathBuf, usize)> {
        app.editor.selected_frame().map(|p| (p.path.clone(), p.line))
    }

    fn names(app: &App) -> Vec<String> {
        (0..).map_while(|i| app.debug_panel.frame(i)).map(|f| f.name.clone()).collect()
    }

    /// The Debug window drawn alone, as text.
    fn drawn(app: &mut App) -> String {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        let phase = app.debug.phase();
        let theme = app.theme.clone();
        let mut term = Terminal::new(TestBackend::new(60, 12)).unwrap();
        term.draw(|f| app.debug_panel.render(f, f.area(), true, &theme, phase)).unwrap();
        term.backend().buffer().content().iter().map(|c| c.symbol()).collect()
    }

    /// An answer to the stop's own `stackTrace`, handled at once.
    fn inject_stack(app: &mut App, thread: i64, frames: Value) {
        let tag = DapTag { epoch: epoch_of(app), kind: TagKind::StackTrace { thread } };
        inject(app, DapBody::Response { tag, result: Ok(json!({ "stackFrames": frames })) });
    }

    fn inject_threads(app: &mut App, threads: Value) {
        let tag = DapTag { epoch: epoch_of(app), kind: TagKind::Threads };
        inject(app, DapBody::Response { tag, result: Ok(json!({ "threads": threads })) });
    }

    /// An answer to a chosen thread's stack, asked under `seq`.
    fn inject_frames(app: &mut App, thread: i64, seq: u64, result: Result<Value, String>) {
        let tag = DapTag { epoch: epoch_of(app), kind: TagKind::Frames { thread, seq } };
        inject(app, DapBody::Response { tag, result: result.map(|f| json!({ "stackFrames": f })) });
    }

    /// Paused on thread 7 with `add` at c.log:4 and `main` at c.log:9, a.log (six lines) open and active.
    async fn paused_in_two(name: &str) -> (App, PathBuf, FakeAdapter, PathBuf, PathBuf) {
        paused_in_two_with(name, caps()).await
    }

    /// `paused_in_two` with an adapter of these capabilities.
    async fn paused_in_two_with(name: &str, caps: Value) -> (App, PathBuf, FakeAdapter, PathBuf, PathBuf) {
        let (mut app, dir) = test_app(name);
        let mut fakes = with_fake_adapters(&mut app, caps, Order::LaunchEarly);
        write_run_toml(&app, DEMO);
        let c = load(&mut app, "c.log", TWELVE);
        let a = six(&mut app);
        let (mut fake, _) = running(&mut app, &mut fakes).await;
        let frames = vec![frame_at(0, "add", &c, 4), frame_at(1, "main", &c, 9)];
        stop_listed(&mut app, &mut fake, 7, frames, json!([{"id": 7, "name": "t"}, {"id": 4, "name": "u"}])).await;
        pump_until(&mut app, |x| point(x).is_some()).await;
        (app, dir, fake, a, c)
    }

    #[tokio::test]
    async fn a_stop_fills_the_frames_and_points_at_the_top() {
        let (app, dir, _fake, _a, c) = paused_in_two("frames-fill").await;
        let top = app.debug_panel.frame(0).unwrap();
        assert_eq!((top.id, top.name.as_str(), top.place.as_deref()), (0, "add", Some("c.log:4")));
        assert_eq!(top.location, Some((c.clone(), 3)));
        let second = app.debug_panel.frame(1).unwrap();
        assert_eq!((second.id, second.name.as_str(), second.place.as_deref()), (1, "main", Some("c.log:9")));
        assert!(app.debug_panel.frame(2).is_none());
        assert_eq!(point(&app), Some((c, 3)));
        assert_eq!(selected(&app), None);
        assert_eq!(app.debug_panel.tab(), DebugTab::Console, "a stop does not switch the tab");
        assert_eq!(app.debug_panel.selected_frame().unwrap().id, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_stop_with_a_thread_asks_the_list_too() {
        let (mut app, dir, mut fakes) = setup("frames-threads-ask", Order::LaunchEarly);
        let _ = six(&mut app);
        let (mut fake, _) = running(&mut app, &mut fakes).await;
        fake.event("stopped", json!({"reason": "breakpoint", "threadId": 7}));
        pump_until(&mut app, |x| thread_of(x) == Some(7)).await;
        let stack = fake.next().await;
        assert_eq!(stack["command"], "stackTrace");
        let threads = fake.next().await;
        assert_eq!(threads["command"], "threads");
        fake.respond(&threads, json!({"threads": [{"id": 7, "name": "a\x1b[31mb\nc"}, {"id": 8}]}));
        pump_until(&mut app, |x| !x.debug_panel.threads().is_empty()).await;
        let got: Vec<(i64, &str)> = app.debug_panel.threads().iter().map(|t| (t.id, t.name.as_str())).collect();
        assert_eq!(got, [(7, "ab c"), (8, "")]);
        assert_quiet(&mut app, &mut fake, "q-threads.log").await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn two_threads_answers_ask_the_stack_once() {
        let (mut app, dir, mut fakes) = setup("frames-threads-twice", Order::LaunchEarly);
        let a = six(&mut app);
        let (mut fake, _) = running(&mut app, &mut fakes).await;
        fake.event("stopped", json!({"reason": "pause"}));
        pump_until(&mut app, |x| x.debug.suspended() && epoch_of(x) > 0).await;
        let first = fake.recv("threads").await;
        press(&mut app, F8);
        let second = fake.recv("threads").await;
        fake.respond(&first, json!({"threads": [{"id": 4, "name": "a"}]}));
        pump_until(&mut app, |x| thread_of(x) == Some(4)).await;
        let stack = fake.recv("stackTrace").await;
        fake.respond(&stack, json!({"stackFrames": [frame(&a, 2)]}));
        fake.respond(&second, json!({"threads": [{"id": 4, "name": "a"}, {"id": 9}]}));
        pump_until(&mut app, |x| x.debug_panel.threads().len() == 2).await;
        assert_quiet(&mut app, &mut fake, "q-twice.log").await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn the_threads_list_failing_is_silent_when_the_thread_is_known() {
        let (mut app, dir, mut fakes) = setup("frames-threads-silent", Order::LaunchEarly);
        let a = six(&mut app);
        let _fake = paused(&mut app, &mut fakes, &a, 3).await;
        pump_until(&mut app, |x| !x.debug_panel.threads().is_empty()).await;
        let before = texts(&app).len();
        let tag = DapTag { epoch: epoch_of(&app), kind: TagKind::Threads };
        inject(&mut app, DapBody::Response { tag, result: Err("boom".into()) });
        assert_eq!(texts(&app).len(), before, "{:?}", texts(&app));
        inject_threads(&mut app, json!([]));
        assert_eq!(texts(&app).len(), before, "{:?}", texts(&app));
        assert_eq!(thread_of(&app), Some(7));
        assert_eq!(app.debug_panel.thread(), Some(7));
        assert_eq!(app.debug_panel.threads().len(), 1, "an empty answer leaves the list as it was");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn choosing_a_frame_moves_the_editor_and_marks_the_line() {
        let (mut app, dir, _fake, _a, c) = paused_in_two("frames-choose").await;
        assert_eq!(app.editor.active_path(), Some(c.as_path()));
        in_frames(&mut app);
        press(&mut app, KeyCode::Down);
        assert_eq!(caret(&app), 8);
        assert_eq!(selected(&app), Some((c.clone(), 8)));
        assert_eq!(point(&app), Some((c.clone(), 3)), "the arrow stays");
        assert!(app.focus.is(PanelId::Debug));
        press(&mut app, KeyCode::Home);
        assert_eq!(caret(&app), 3);
        assert_eq!(selected(&app), None, "the top frame is the execution point");
        assert!(app.focus.is(PanelId::Debug));
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Enter);
        assert!(app.focus.is(PanelId::Editor), "Enter moves focus to the editor");
        assert_eq!(caret(&app), 8);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_frame_in_an_unopened_file_opens_unfocused() {
        let (mut app, dir, mut fakes) = setup("frames-unopened", Order::LaunchEarly);
        let a = six(&mut app);
        let b = app.workspace.root.join("b.log");
        std::fs::write(&b, "b0\nb1\nb2\nb3\n").unwrap();
        let (mut fake, _) = running(&mut app, &mut fakes).await;
        let frames = vec![frame_at(0, "top", &a, 3), frame_at(1, "caller", &b, 3)];
        stop_listed(&mut app, &mut fake, 7, frames, json!([{"id": 7}])).await;
        pump_until(&mut app, |x| point(x).is_some()).await;
        in_frames(&mut app);
        press(&mut app, KeyCode::Down);
        pump_until(&mut app, |x| x.editor.index_of(&b).is_some()).await;
        assert_eq!(app.editor.active_path(), Some(b.as_path()));
        assert_eq!(caret(&app), 2);
        assert!(app.focus.is(PanelId::Debug));
        assert_eq!(selected(&app), Some((b, 2)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn two_quick_choices_end_on_the_last() {
        for d_first in [false, true] {
            let (mut app, dir, mut fakes) = setup(&format!("frames-quick-{d_first}"), Order::LaunchEarly);
            let a = six(&mut app);
            let b = app.workspace.root.join("b.log");
            let d = app.workspace.root.join("d.log");
            std::fs::write(&b, "b0\nb1\nb2\nb3\n").unwrap();
            std::fs::write(&d, "d0\nd1\nd2\nd3\nd4\n").unwrap();
            let (mut fake, _) = running(&mut app, &mut fakes).await;
            let frames = vec![frame_at(0, "top", &a, 3), frame_at(1, "mid", &b, 2), frame_at(2, "low", &d, 4)];
            stop_listed(&mut app, &mut fake, 7, frames, json!([{"id": 7}])).await;
            pump_until(&mut app, |x| point(x).is_some()).await;
            in_frames(&mut app);
            press(&mut app, KeyCode::Down);
            press(&mut app, KeyCode::Down);
            // Both reads are in flight; whichever lands first, the view ends on the last choice.
            let mut loaded = Vec::new();
            while loaded.len() < 2 {
                match tokio::time::timeout(std::time::Duration::from_secs(5), app.bus_rx.recv()).await.expect("a file read in time") {
                    Some(m @ AppMsg::FileLoaded { .. }) => loaded.push(m),
                    Some(_) => {}
                    None => panic!("bus closed"),
                }
            }
            loaded.sort_by_key(|m| matches!(m, AppMsg::FileLoaded { path, .. } if *path == d) != d_first);
            for m in loaded {
                app.handle_msg(m);
            }
            assert_eq!(app.editor.active_path(), Some(d.as_path()), "d_first {d_first}");
            assert_eq!(caret(&app), 3, "d_first {d_first}");
            assert_eq!(selected(&app), Some((d, 3)), "d_first {d_first}");
            assert_eq!(app.editor.index_of(&b), None, "the first choice is over");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// Handles the adapter's messages until a file read lands, and returns the read unhandled.
    async fn held_read(app: &mut App) -> AppMsg {
        loop {
            match tokio::time::timeout(std::time::Duration::from_secs(5), app.bus_rx.recv()).await.expect("a file read in time") {
                Some(m @ AppMsg::FileLoaded { .. }) => return m,
                Some(m @ AppMsg::Dap(_)) => app.handle_msg(m),
                Some(_) => {}
                None => panic!("bus closed"),
            }
        }
    }

    /// `a.log` open, `b.log` written and not opened, a running session; a stop in `b.log` line 3 has its read held back.
    async fn stopped_in_unopened(name: &str) -> (App, PathBuf, FakeAdapter, PathBuf, PathBuf, AppMsg) {
        let (mut app, dir, mut fakes) = setup(name, Order::LaunchEarly);
        let a = six(&mut app);
        let b = app.workspace.root.join("b.log");
        std::fs::write(&b, "b0\nb1\nb2\nb3\n").unwrap();
        let (mut fake, _) = running(&mut app, &mut fakes).await;
        stop(&mut app, &mut fake, 7, frame(&b, 3)).await;
        let held = held_read(&mut app).await;
        (app, dir, fake, a, b, held)
    }

    #[tokio::test]
    async fn a_read_after_the_stop_ended_moves_nothing() {
        let (mut app, dir, mut fake, a, b, held) = stopped_in_unopened("late-ended").await;
        press(&mut app, KeyCode::F(8));
        let next = fake.recv("next").await;
        fake.respond(&next, json!({}));
        pump_until(&mut app, |x| point(x).is_none()).await;
        app.handle_msg(held);
        assert_eq!(app.editor.active_path(), Some(a.as_path()));
        assert_eq!(caret(&app), 0);
        assert_eq!(app.editor.index_of(&b), None, "no tab");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_read_while_stopping_moves_nothing() {
        let (mut app, dir, _fake, a, b, held) = stopped_in_unopened("late-stopping").await;
        inject(&mut app, DapBody::Phase(Phase::Stopping));
        app.handle_msg(held);
        assert_eq!(app.editor.active_path(), Some(a.as_path()));
        assert_eq!(app.editor.index_of(&b), None, "no tab");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_later_stop_in_an_open_file_beats_the_read() {
        let (mut app, dir, mut fake, a, b, held) = stopped_in_unopened("late-stop-open").await;
        stop_at(&mut app, &mut fake, 7, &a, 4).await;
        app.handle_msg(held);
        assert_eq!(app.editor.active_path(), Some(a.as_path()));
        assert_eq!(caret(&app), 3);
        assert_eq!(app.editor.index_of(&b), None, "no tab");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_later_stop_with_no_source_ends_the_read() {
        let (mut app, dir, mut fake, a, b, held) = stopped_in_unopened("late-stop-nosource").await;
        stop(&mut app, &mut fake, 7, json!({"id": 0, "name": "libc", "line": 0, "column": 0})).await;
        pump_until(&mut app, |x| texts(x).iter().any(|t| t.starts_with("Paused in libc"))).await;
        app.handle_msg(held);
        assert_eq!(app.editor.active_path(), Some(a.as_path()));
        assert_eq!(app.editor.index_of(&b), None, "no tab");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_choice_in_an_open_file_beats_the_stops_read() {
        let (mut app, dir, mut fakes) = setup("late-choice-open", Order::LaunchEarly);
        let a = six(&mut app);
        let b = app.workspace.root.join("b.log");
        std::fs::write(&b, "b0\nb1\nb2\nb3\n").unwrap();
        let (mut fake, _) = running(&mut app, &mut fakes).await;
        let frames = vec![frame_at(0, "top", &b, 3), frame_at(1, "caller", &a, 4)];
        stop_frames(&mut app, &mut fake, 7, frames, json!([{"id": 7}])).await;
        let held = held_read(&mut app).await;
        pump_until(&mut app, |x| !x.debug_panel.threads().is_empty()).await;
        in_frames(&mut app);
        press(&mut app, KeyCode::Down);
        assert_eq!(app.editor.active_path(), Some(a.as_path()));
        assert_eq!(caret(&app), 3);
        app.handle_msg(held);
        assert_eq!(app.editor.active_path(), Some(a.as_path()));
        assert_eq!(caret(&app), 3);
        assert_eq!(app.editor.index_of(&b), None, "no tab");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_chosen_thread_ends_the_read() {
        let (mut app, dir, mut fakes) = setup("late-thread", Order::LaunchEarly);
        let a = six(&mut app);
        let b = app.workspace.root.join("b.log");
        std::fs::write(&b, "b0\nb1\nb2\nb3\n").unwrap();
        let (mut fake, _) = running(&mut app, &mut fakes).await;
        let frames = vec![frame_at(0, "top", &a, 3), frame_at(1, "caller", &b, 2)];
        stop_listed(&mut app, &mut fake, 7, frames, json!([{"id": 7}, {"id": 4}])).await;
        in_frames(&mut app);
        press(&mut app, KeyCode::Down);
        let held = held_read(&mut app).await;
        app.perform(Action::Debug(DebugAction::SelectThread(4)));
        app.handle_msg(held);
        assert_eq!(app.editor.active_path(), Some(a.as_path()));
        assert_eq!(app.editor.index_of(&b), None, "no tab");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_frame_with_no_file_ends_the_read() {
        let (mut app, dir, mut fakes) = setup("late-nofile", Order::LaunchEarly);
        let a = six(&mut app);
        let b = app.workspace.root.join("b.log");
        std::fs::write(&b, "b0\nb1\nb2\nb3\n").unwrap();
        let (mut fake, _) = running(&mut app, &mut fakes).await;
        let frames =
            vec![frame_at(0, "top", &a, 3), frame_at(1, "caller", &b, 2), json!({"id": 2, "name": "libc", "line": 0, "column": 0})];
        stop_listed(&mut app, &mut fake, 7, frames, json!([{"id": 7}])).await;
        app.debug_choose_frame(1, false);
        let held = held_read(&mut app).await;
        app.debug_choose_frame(2, false);
        app.handle_msg(held);
        assert_eq!(app.editor.active_path(), Some(a.as_path()));
        assert_eq!(app.editor.index_of(&b), None, "no tab");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_stop_read_leaves_the_users_goto() {
        for user_first in [true, false] {
            let (mut app, dir, mut fakes) = setup(&format!("late-goto-{user_first}"), Order::LaunchEarly);
            let _a = six(&mut app);
            let b = app.workspace.root.join("b.log");
            let u = app.workspace.root.join("u.log");
            std::fs::write(&b, "b0\nb1\nb2\nb3\n").unwrap();
            std::fs::write(&u, "u0\nu1\nu2\nu3\nu4\nu5\n").unwrap();
            let (mut fake, _) = running(&mut app, &mut fakes).await;
            app.open_file_at(u.clone(), 4, 0);
            let user = held_read(&mut app).await;
            stop(&mut app, &mut fake, 7, frame(&b, 3)).await;
            let debug = held_read(&mut app).await;
            let want = Some((u.clone(), GotoTarget::Char { line: 4, col: 0 }));
            assert_eq!(app.pending_goto, want, "not overwritten");
            if user_first {
                app.handle_msg(user);
                assert_eq!(app.editor.active_path(), Some(u.as_path()));
                assert_eq!(caret(&app), 4);
                assert_eq!(app.pending_goto, None);
                app.handle_msg(debug);
                assert_eq!(app.editor.active_path(), Some(b.as_path()));
                assert_eq!(caret(&app), 2);
            } else {
                app.handle_msg(debug);
                assert_eq!(app.editor.active_path(), Some(b.as_path()));
                assert_eq!(caret(&app), 2);
                assert_eq!(app.pending_goto, want, "still the user's");
                app.handle_msg(user);
                assert_eq!(app.editor.active_path(), Some(u.as_path()));
                assert_eq!(caret(&app), 4);
            }
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[tokio::test]
    async fn a_stop_read_takes_its_own_line_when_the_user_asked_for_the_same_file() {
        let (mut app, dir, mut fakes) = setup("late-goto-same", Order::LaunchEarly);
        let _a = six(&mut app);
        let b = app.workspace.root.join("b.log");
        std::fs::write(&b, "b0\nb1\nb2\nb3\n").unwrap();
        let (mut fake, _) = running(&mut app, &mut fakes).await;
        app.open_file_at(b.clone(), 3, 0);
        let user = held_read(&mut app).await;
        stop(&mut app, &mut fake, 7, frame(&b, 2)).await;
        let debug = held_read(&mut app).await;
        app.handle_msg(debug);
        assert_eq!(app.editor.active_path(), Some(b.as_path()));
        assert_eq!(caret(&app), 1, "the stop's line, not the user's");
        assert_eq!(app.pending_goto, Some((b.clone(), GotoTarget::Char { line: 3, col: 0 })), "still the user's");
        let tabs = app.editor.tab_names();
        app.handle_msg(user);
        assert_eq!(app.editor.tab_names(), tabs, "the same tab");
        assert_eq!(caret(&app), 3, "the user's line");
        assert_eq!(app.pending_goto, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_read_landing_between_the_next_stops_two_messages_is_dropped() {
        let (mut app, dir, mut fakes) = setup("late-next-stop", Order::LaunchEarly);
        let a = six(&mut app);
        let b = app.workspace.root.join("b.log");
        std::fs::write(&b, "b0\nb1\nb2\nb3\n").unwrap();
        let (mut fake, _) = running(&mut app, &mut fakes).await;
        stop(&mut app, &mut fake, 7, frame(&b, 2)).await;
        let held = held_read(&mut app).await;
        let epoch = epoch_of(&app) + 1;
        inject(&mut app, DapBody::Phase(Phase::Running));
        inject(&mut app, DapBody::Running { epoch });
        // `Phase` and `Stopped` are two sends, so the read finds the program paused and its stop not yet told.
        inject(&mut app, DapBody::Phase(Phase::Suspended));
        app.handle_msg(held);
        assert_eq!(app.editor.active_path(), Some(a.as_path()));
        assert_eq!(app.editor.index_of(&b), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_focused_choices_read_takes_focus_when_it_lands() {
        let (mut app, dir, mut fakes) = setup("late-focus-choice", Order::LaunchEarly);
        let a = six(&mut app);
        let b = app.workspace.root.join("b.log");
        std::fs::write(&b, "b0\nb1\nb2\nb3\n").unwrap();
        let (mut fake, _) = running(&mut app, &mut fakes).await;
        let frames = vec![frame_at(0, "top", &a, 3), frame_at(1, "caller", &b, 2)];
        stop_listed(&mut app, &mut fake, 7, frames, json!([{"id": 7}])).await;
        in_frames(&mut app);
        app.debug_choose_frame(1, true);
        let held = held_read(&mut app).await;
        assert!(app.focus.is(PanelId::Debug));
        app.handle_msg(held);
        assert_eq!(app.editor.active_path(), Some(b.as_path()));
        assert_eq!(caret(&app), 1);
        assert!(app.focus.is(PanelId::Editor));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_stop_read_does_not_take_focus() {
        let (mut app, dir, mut fakes) = setup("late-focus-stop", Order::LaunchEarly);
        let _a = six(&mut app);
        let b = app.workspace.root.join("b.log");
        std::fs::write(&b, "b0\nb1\nb2\nb3\n").unwrap();
        let (mut fake, _) = running(&mut app, &mut fakes).await;
        app.focus.set(PanelId::Debug);
        stop(&mut app, &mut fake, 7, frame(&b, 3)).await;
        let held = held_read(&mut app).await;
        app.handle_msg(held);
        assert_eq!(app.editor.active_path(), Some(b.as_path()));
        assert_eq!(caret(&app), 2);
        assert!(app.focus.is(PanelId::Debug));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_stale_read_that_failed_is_silent() {
        let (mut app, dir, mut fake, a, b, held) = stopped_in_unopened("late-failed").await;
        stop_at(&mut app, &mut fake, 7, &a, 4).await;
        let AppMsg::FileLoaded { view, .. } = held else { panic!("a file read") };
        let toasts = texts(&app).len();
        let generation = app.workspace.generation;
        app.handle_msg(AppMsg::FileLoaded {
            generation,
            path: b.clone(),
            mtime: None,
            result: Err(std::io::Error::other("gone")),
            focus: false,
            view,
        });
        assert_eq!(texts(&app).len(), toasts, "{:?}", texts(&app));
        assert_eq!(app.editor.index_of(&b), None, "no tab");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_frame_with_no_file_moves_nothing() {
        let (mut app, dir, mut fakes) = setup("frames-nofile", Order::LaunchEarly);
        let c = load(&mut app, "c.log", TWELVE);
        let _a = six(&mut app);
        let (mut fake, _) = running(&mut app, &mut fakes).await;
        let frames = vec![
            frame_at(0, "add", &c, 4),
            frame_at(1, "main", &c, 9),
            json!({"id": 2, "name": "libc", "line": 0, "column": 0}),
            json!({"id": 3, "name": "ref", "line": 3, "column": 1, "source": {"path": c.to_string_lossy(), "sourceReference": 5}}),
            json!({"id": 4, "name": "zero", "line": 0, "column": 1, "source": {"path": c.to_string_lossy()}}),
        ];
        stop_listed(&mut app, &mut fake, 7, frames, json!([{"id": 7}])).await;
        pump_until(&mut app, |x| point(x).is_some()).await;
        assert_eq!(app.debug_panel.frame(2).unwrap().place, None);
        assert_eq!(app.debug_panel.frame(3).unwrap().place, None, "a sourceReference is not a file");
        assert_eq!(app.debug_panel.frame(4).unwrap().place, None, "line 0 is no line");
        let toasts = texts(&app).len();
        for k in 2..5 {
            app.debug_choose_frame(1, false);
            assert_eq!(selected(&app), Some((c.clone(), 8)), "a marked frame first");
            app.debug_choose_frame(k, false);
            assert_eq!(selected(&app), None, "frame {k}");
            assert_eq!(app.editor.active_path(), Some(c.as_path()), "frame {k}");
            assert_eq!(caret(&app), 8, "frame {k}");
            assert_eq!(texts(&app).len(), toasts, "frame {k}: {:?}", texts(&app));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn running_clears_the_stack() {
        for step in [true, false] {
            let (mut app, dir, mut fake, _a, _c) = paused_in_two(&format!("frames-running-{step}")).await;
            in_frames(&mut app);
            press(&mut app, KeyCode::Down);
            assert!(selected(&app).is_some());
            let seq = app.debug_panel.selection_seq();
            if step {
                press(&mut app, F8);
            } else {
                fake.event("continued", json!({"threadId": 7}));
            }
            pump_until(&mut app, |x| point(x).is_none() && x.debug.phase() == Some(Phase::Running)).await;
            assert!(app.debug_panel.frame(0).is_none(), "step {step}");
            assert!(app.debug_panel.threads().is_empty(), "step {step}");
            assert_eq!(app.debug_panel.thread(), Some(7), "step {step}: the thread stays for Pause");
            assert_eq!(selected(&app), None, "step {step}");
            assert!(app.debug_panel.selection_seq() > seq, "step {step}");
            app.perform(Action::Debug(DebugAction::Pause));
            assert_eq!(fake.recv("pause").await["arguments"]["threadId"], 7);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[tokio::test]
    async fn the_end_a_start_and_a_root_switch_clear_the_stack() {
        for what in ["end", "start", "root"] {
            let (mut app, dir, _fake, _a, _c) = paused_in_two(&format!("frames-clear-{what}")).await;
            in_frames(&mut app);
            press(&mut app, KeyCode::Down);
            assert!(selected(&app).is_some() && app.debug_panel.frame(0).is_some());
            match what {
                "end" => {
                    app.perform(Action::Debug(DebugAction::Stop));
                    dap_until(&mut app, gone).await;
                }
                "start" => app.perform(Action::Debug(DebugAction::Start)),
                _ => app.debug_root_changed(),
            }
            assert_eq!(selected(&app), None, "{what}");
            assert!(app.debug_panel.frame(0).is_none(), "{what}");
            assert!(app.debug_panel.threads().is_empty(), "{what}");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[tokio::test]
    async fn a_second_stop_starts_again() {
        let (mut app, dir, mut fake, _a, c) = paused_in_two("frames-second-stop").await;
        let seq = app.debug_panel.selection_seq();
        app.perform(Action::Debug(DebugAction::SelectThread(4)));
        let ask = fake.recv("stackTrace").await;
        assert_eq!(ask["arguments"]["threadId"], 4);
        let chosen = app.debug_panel.selection_seq();
        assert!(chosen > seq);
        inject_frames(&mut app, 4, chosen, Ok(json!([frame_at(0, "x", &c, 6), frame_at(1, "y", &c, 8)])));
        assert_eq!(selected(&app), Some((c.clone(), 5)), "row 0 of the chosen thread is not the arrow");
        // Another stop with no `Running` between.
        let before = epoch_of(&app);
        fake.event("stopped", json!({"reason": "breakpoint", "threadId": 9}));
        pump_until(&mut app, |x| epoch_of(x) > before).await;
        assert_eq!(app.debug_panel.thread(), Some(9));
        assert_eq!(selected(&app), None);
        assert_eq!(thread_of(&app), Some(9));
        let req = fake.recv("stackTrace").await;
        assert_eq!(req["arguments"]["threadId"], 9);
        fake.respond(&req, json!({"stackFrames": [frame_at(0, "nine", &c, 2)]}));
        pump_until(&mut app, |x| x.debug_panel.frame(0).is_some()).await;
        assert_eq!(names(&app), ["nine"]);
        assert_eq!(point(&app), Some((c, 1)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn choosing_a_thread_asks_its_stack_and_steps_it() {
        let (mut app, dir, mut fake, _a, c) = paused_in_two("frames-thread").await;
        in_frames(&mut app);
        press(&mut app, KeyCode::Char('t'));
        let menu = app.menu.as_ref().expect("the thread menu");
        let rows: Vec<(String, bool, Option<Action>)> = menu.items.iter().map(|i| (i.label.clone(), i.enabled, i.action.clone())).collect();
        assert_eq!(
            rows,
            [
                ("Thread 7: t".to_string(), false, Some(Action::Debug(DebugAction::SelectThread(7)))),
                ("Thread 4: u".to_string(), true, Some(Action::Debug(DebugAction::SelectThread(4)))),
            ]
        );
        app.menu = None;
        app.perform(Action::Debug(DebugAction::SelectThread(4)));
        let ask = fake.recv("stackTrace").await;
        assert_eq!(ask["arguments"], json!({"threadId": 4, "startFrame": 0, "levels": 20}));
        assert!(app.debug_panel.frame(0).is_none(), "emptied until the answer");
        assert!(drawn(&mut app).contains("Reading the stack…"));
        fake.respond(&ask, json!({"stackFrames": [frame_at(0, "w", &c, 6), frame_at(1, "z", &c, 7)]}));
        pump_until(&mut app, |x| x.debug_panel.frame(0).is_some()).await;
        assert_eq!(names(&app), ["w", "z"]);
        assert_eq!(selected(&app), Some((c.clone(), 5)));
        assert_eq!(point(&app), Some((c, 3)), "the arrow stays on the stopped thread");
        press(&mut app, F8);
        assert_eq!(fake.recv("next").await["arguments"]["threadId"], 4);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn steps_and_pause_follow_the_shown_thread() {
        let (mut app, dir, mut fake, _a, c) = paused_in_two("frames-follow-thread").await;
        app.perform(Action::Debug(DebugAction::SelectThread(4)));
        let ask = fake.recv("stackTrace").await;
        assert_eq!(ask["arguments"]["threadId"], 4);
        fake.respond(&ask, json!({"stackFrames": [frame_at(0, "w", &c, 6)]}));
        pump_until(&mut app, |x| x.debug_panel.frame(0).is_some()).await;
        press(&mut app, F8);
        let next = fake.recv("next").await;
        assert_eq!(next["arguments"]["threadId"], 4);
        fake.respond(&next, json!({}));
        pump_until(&mut app, |x| point(x).is_none() && x.debug.phase() == Some(Phase::Running)).await;
        assert_eq!(app.debug_panel.thread(), Some(4), "the thread stays through Running");
        app.perform(Action::Debug(DebugAction::Pause));
        let pause = fake.next().await;
        assert_eq!(pause["command"], "pause", "no threads request before the pause");
        assert_eq!(pause["arguments"]["threadId"], 4);
        fake.respond(&pause, json!({}));
        let before = epoch_of(&app);
        fake.event("stopped", json!({"reason": "breakpoint", "threadId": 9}));
        pump_until(&mut app, |x| epoch_of(x) > before && x.debug.session.as_ref().is_some_and(|l| l.last_stop.is_some())).await;
        assert_eq!(app.debug_panel.thread(), Some(9), "the stop's thread is chosen");
        let stack = fake.recv("stackTrace").await;
        assert_eq!(stack["arguments"]["threadId"], 9);
        fake.respond(&stack, json!({"stackFrames": [frame_at(0, "nine", &c, 2)]}));
        pump_until(&mut app, |x| x.debug_panel.frame(0).is_some()).await;
        assert_eq!(app.debug_panel.thread(), Some(9));
        press(&mut app, F8);
        assert_eq!(fake.recv("next").await["arguments"]["threadId"], 9);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn an_older_choice_is_dropped() {
        for (n, order_swapped) in [false, true].into_iter().enumerate() {
            let (mut app, dir, _fake, _a, c) = paused_in_two(&format!("frames-older-{n}")).await;
            inject_threads(&mut app, json!([{"id": 7}, {"id": 4}, {"id": 9}]));
            app.perform(Action::Debug(DebugAction::SelectThread(4)));
            let seq4 = app.debug_panel.selection_seq();
            app.perform(Action::Debug(DebugAction::SelectThread(9)));
            let seq9 = app.debug_panel.selection_seq();
            assert!(seq9 > seq4);
            let nine = Ok(json!([frame_at(0, "nine", &c, 6)]));
            let four = Ok(json!([frame_at(0, "four", &c, 7)]));
            if order_swapped {
                inject_frames(&mut app, 4, seq4, four);
                assert!(app.debug_panel.frame(0).is_none(), "the older answer is dropped");
                inject_frames(&mut app, 9, seq9, nine);
            } else {
                inject_frames(&mut app, 9, seq9, nine);
                inject_frames(&mut app, 4, seq4, four);
            }
            assert_eq!(names(&app), ["nine"]);
            assert_eq!(selected(&app), Some((c.clone(), 5)));
            // The same with an error: no toast.
            let toasts = texts(&app).len();
            inject_frames(&mut app, 4, seq4, Err("list index out of range".into()));
            assert_eq!(texts(&app).len(), toasts, "{:?}", texts(&app));
            assert_eq!(names(&app), ["nine"]);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[tokio::test]
    async fn the_stops_answer_after_a_choice_sets_only_the_point() {
        let (mut app, dir, mut fakes) = setup("frames-stop-late", Order::LaunchEarly);
        let c = load(&mut app, "c.log", TWELVE);
        let a = six(&mut app);
        let (fake, _) = running(&mut app, &mut fakes).await;
        fake.event("stopped", json!({"reason": "breakpoint", "threadId": 7}));
        pump_until(&mut app, |x| thread_of(x) == Some(7)).await;
        inject_threads(&mut app, json!([{"id": 7}, {"id": 4}]));
        app.perform(Action::Debug(DebugAction::SelectThread(4)));
        // The stop's own answer arrives after the choice.
        inject_stack(&mut app, 7, json!([frame_at(0, "add", &c, 4)]));
        assert_eq!(point(&app), Some((c.clone(), 3)));
        assert!(app.debug_panel.frame(0).is_none(), "the list is the chosen thread's, still awaited");
        assert_eq!(app.editor.active_path(), Some(a.as_path()), "the view did not move");
        // A sourceless top frame: no point, and no toast either.
        let toasts = texts(&app).len();
        inject_stack(&mut app, 7, json!([{"id": 0, "name": "libc", "line": 0}]));
        assert_eq!(point(&app), None);
        assert_eq!(texts(&app).len(), toasts, "{:?}", texts(&app));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_chosen_answer_and_a_choice_need_a_pause() {
        let (mut app, dir, _fake, _a, c) = paused_in_two("frames-need-pause").await;
        in_frames(&mut app);
        press(&mut app, KeyCode::Home);
        inject(&mut app, DapBody::Phase(Phase::Stopping));
        let (line, tab) = (caret(&app), app.editor.active_path().map(Path::to_path_buf));
        app.debug_choose_frame(1, false);
        assert_eq!(selected(&app), None);
        assert_eq!((caret(&app), app.editor.active_path().map(Path::to_path_buf)), (line, tab));
        let seq = app.debug_panel.selection_seq();
        inject_frames(&mut app, 7, seq, Ok(json!([frame_at(0, "other", &c, 9)])));
        assert_eq!(names(&app), ["add", "main"], "the answer of the current seq is not applied while stopping");
        assert_eq!(selected(&app), None);
        // A menu left open: the thread is in the list still, the program is not paused.
        app.perform(Action::Debug(DebugAction::SelectThread(4)));
        assert_eq!(thread_of(&app), Some(7));
        assert_eq!(app.debug_panel.thread(), Some(7));
        assert_eq!(app.debug_panel.selection_seq(), seq);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_failed_stack_says_no_frames() {
        let (mut app, dir, mut fakes) = setup("frames-failed", Order::LaunchEarly);
        let _ = six(&mut app);
        let (fake, _) = running(&mut app, &mut fakes).await;
        fake.event("stopped", json!({"reason": "breakpoint", "threadId": 7}));
        pump_until(&mut app, |x| thread_of(x) == Some(7)).await;
        in_frames(&mut app);
        assert!(drawn(&mut app).contains("Reading the stack…"));
        let tag = DapTag { epoch: epoch_of(&app), kind: TagKind::StackTrace { thread: 7 } };
        inject(&mut app, DapBody::Response { tag, result: Err("boom".into()) });
        assert_eq!(last(&app), (Level::Warn, "Could not read the stack: boom".to_string()));
        assert!(drawn(&mut app).contains("No frames"));
        // The chosen thread's stack.
        inject_threads(&mut app, json!([{"id": 7}, {"id": 4}]));
        app.perform(Action::Debug(DebugAction::SelectThread(4)));
        assert!(drawn(&mut app).contains("Reading the stack…"));
        let seq = app.debug_panel.selection_seq();
        inject_frames(&mut app, 4, seq, Err("bang".into()));
        assert_eq!(last(&app), (Level::Warn, "Could not read the stack: bang".to_string()));
        assert!(drawn(&mut app).contains("No frames"));
        // While stopping, silent.
        let toasts = texts(&app).len();
        inject(&mut app, DapBody::Phase(Phase::Stopping));
        inject_frames(&mut app, 4, seq, Err("late".into()));
        assert_eq!(texts(&app).len(), toasts, "{:?}", texts(&app));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn show_execution_point_goes_back_to_the_top() {
        let (mut app, dir, _fake, _a, c) = paused_in_two("frames-alt-f10").await;
        in_frames(&mut app);
        press(&mut app, KeyCode::Down);
        assert_eq!(selected(&app), Some((c.clone(), 8)));
        assert_eq!(app.debug_panel.selected_frame().unwrap().id, 1);
        app.handle_key(key(KeyCode::F(10), KeyModifiers::ALT));
        assert_eq!(selected(&app), None);
        assert_eq!(app.debug_panel.selected_frame().unwrap().id, 0, "row 0 is the arrow's");
        assert_eq!(caret(&app), 3);
        assert!(app.focus.is(PanelId::Editor));
        // Another thread chosen: its row 0 is not the arrow, so the row selection stays.
        inject_threads(&mut app, json!([{"id": 7}, {"id": 4}]));
        app.perform(Action::Debug(DebugAction::SelectThread(4)));
        let seq = app.debug_panel.selection_seq();
        inject_frames(&mut app, 4, seq, Ok(json!([frame_at(0, "x", &c, 6), frame_at(1, "y", &c, 8)])));
        in_frames(&mut app);
        press(&mut app, KeyCode::Down);
        assert_eq!(selected(&app), Some((c.clone(), 7)));
        app.handle_key(key(KeyCode::F(10), KeyModifiers::ALT));
        assert_eq!(selected(&app), None, "the mark goes");
        assert_eq!(app.debug_panel.selected_frame().unwrap().id, 1, "the selection stays");
        assert_eq!(caret(&app), 3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_stops_toast_is_the_same_on_both_tabs() {
        use crate::dap::panel::TABS;
        for tab in TABS {
            let toast = |app: &App| texts(app).contains(&"Paused (breakpoint)".to_string());
            let (mut app, dir, mut fakes) = setup(&format!("frames-toast-{tab:?}"), Order::LaunchEarly);
            let a = six(&mut app);
            let (mut fake, _) = running(&mut app, &mut fakes).await;
            app.debug_panel.set_tab(tab);
            stop_at(&mut app, &mut fake, 7, &a, 3).await;
            assert!(!toast(&app), "{tab:?} shown: {:?}", texts(&app));
            app.layout.hide(ToolWindowId::Debug);
            stop_at(&mut app, &mut fake, 7, &a, 4).await;
            assert!(toast(&app), "{tab:?} hidden: {:?}", texts(&app));
            let _ = std::fs::remove_dir_all(&dir);
            let (mut app, dir, mut fakes) = setup(&format!("frames-toast-covered-{tab:?}"), Order::LaunchEarly);
            let a = six(&mut app);
            let (mut fake, _) = running(&mut app, &mut fakes).await;
            app.debug_panel.set_tab(tab);
            app.layout.toggle_maximize(ToolWindowId::Project);
            stop_at(&mut app, &mut fake, 7, &a, 3).await;
            assert!(toast(&app), "{tab:?} covered: {:?}", texts(&app));
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[tokio::test]
    async fn the_tab_keys_work_in_the_debug_window() {
        let (mut app, dir, mut fakes) = setup("frames-tab-keys", Order::LaunchEarly);
        let _a = six(&mut app);
        let b = load(&mut app, "b2.log", "x\ny\n");
        let _ = running(&mut app, &mut fakes).await;
        app.focus.set(PanelId::Debug);
        assert_eq!(app.debug_panel.tab(), DebugTab::Console);
        app.handle_key(key(KeyCode::Right, KeyModifiers::ALT));
        assert_eq!(app.debug_panel.tab(), DebugTab::Frames);
        app.handle_key(key(KeyCode::Left, KeyModifiers::ALT));
        assert_eq!(app.debug_panel.tab(), DebugTab::Console);
        app.handle_key(key(KeyCode::Left, KeyModifiers::ALT));
        assert_eq!(app.debug_panel.tab(), DebugTab::Disassembly);
        app.handle_key(key(KeyCode::Right, KeyModifiers::ALT));
        assert_eq!(app.debug_panel.tab(), DebugTab::Console);
        // Elsewhere the keys are the editor's.
        app.focus.set(PanelId::Project);
        assert_eq!(app.editor.active_path(), Some(b.as_path()));
        app.handle_key(key(KeyCode::Right, KeyModifiers::ALT));
        assert_ne!(app.editor.active_path(), Some(b.as_path()), "the editor's tab changed");
        assert_eq!(app.debug_panel.tab(), DebugTab::Console);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_build_shows_the_console() {
        for tab in [DebugTab::Frames, DebugTab::Variables] {
            let (mut app, dir) = test_app(&format!("build-tab-{tab:?}"));
            let _fakes = with_fake_adapters(&mut app, caps(), Order::LaunchDeferred);
            write_run_toml(&app, &build_toml(SLEEPER, ARTIFACT_LAUNCH));
            app.debug_panel.set_tab(tab);
            let _sleeper = building(&mut app).await;
            assert_eq!(app.debug_panel.tab(), DebugTab::Console, "from {tab:?}");
            ctrl_f2(&mut app);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[tokio::test]
    async fn a_stop_with_no_thread_and_no_threads_says_no_frames() {
        for (n, failed) in [true, false].into_iter().enumerate() {
            let (mut app, dir, mut fakes) = setup(&format!("frames-no-thread-{n}"), Order::LaunchEarly);
            let _ = six(&mut app);
            let (fake, _) = running(&mut app, &mut fakes).await;
            fake.event("stopped", json!({"reason": "pause"}));
            pump_until(&mut app, |x| x.debug.suspended() && epoch_of(x) > 0).await;
            in_frames(&mut app);
            assert!(drawn(&mut app).contains("Reading the stack…"), "failed {failed}");
            let tag = DapTag { epoch: epoch_of(&app), kind: TagKind::Threads };
            let result = if failed { Err("boom".to_string()) } else { Ok(json!({ "threads": [] })) };
            inject(&mut app, DapBody::Response { tag, result });
            let toast = if failed { "Could not read the threads: boom" } else { "The adapter reports no threads" };
            assert_eq!(last(&app), (Level::Warn, toast.to_string()));
            let text = drawn(&mut app);
            assert!(text.contains("No frames") && !text.contains("Reading the stack"), "failed {failed}: {text}");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[tokio::test]
    async fn a_frame_name_and_place_are_one_clean_line() {
        let dirty = "x\x1b[31my\nz";
        let frame: StackFrame =
            serde_json::from_value(json!({"id": 0, "name": dirty, "line": 4, "source": {"path": "/tmp/q\u{1b}[31mr\ns.c"}})).unwrap();
        let row = frame_row(&frame, Path::new("/tmp"));
        assert_eq!((row.name.as_str(), row.place.as_deref()), ("xy z", Some("qr s.c:4")));
        // The toast of a stop with no source.
        let (mut app, dir, mut fakes) = setup("frames-dirty-toast", Order::LaunchEarly);
        let _ = six(&mut app);
        let (mut fake, _) = running(&mut app, &mut fakes).await;
        stop(&mut app, &mut fake, 7, json!({"id": 0, "name": dirty, "line": 0})).await;
        pump_until(&mut app, |x| texts(x).iter().any(|t| t.starts_with("Paused in"))).await;
        assert_eq!(last(&app), (Level::Info, "Paused in xy z, no source".to_string()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn choosing_a_thread_needs_the_window_shown_and_a_list() {
        let (mut app, dir, _fake, _a, _c) = paused_in_two("frames-choose-hidden").await;
        app.layout.hide(ToolWindowId::Debug);
        let tab = app.debug_panel.tab();
        app.perform(Action::Debug(DebugAction::ChooseThread));
        assert_eq!(last(&app), (Level::Info, "The Debug window is not shown".to_string()));
        assert!(app.menu.is_none(), "no menu at stale places");
        assert_eq!(app.debug_panel.tab(), tab, "a hidden tab is not switched");
        let _ = std::fs::remove_dir_all(&dir);
        // No list: the adapter answered none, or `threads` failed. The stop's own thread is known either way.
        for (n, failed) in [false, true].into_iter().enumerate() {
            let (mut app, dir, mut fakes) = setup(&format!("frames-choose-empty-{n}"), Order::LaunchEarly);
            let c = load(&mut app, "c.log", TWELVE);
            let _ = six(&mut app);
            let (fake, _) = running(&mut app, &mut fakes).await;
            fake.event("stopped", json!({"reason": "breakpoint", "threadId": 7}));
            pump_until(&mut app, |x| thread_of(x) == Some(7)).await;
            inject_stack(&mut app, 7, json!([frame_at(0, "add", &c, 4)]));
            let tag = DapTag { epoch: epoch_of(&app), kind: TagKind::Threads };
            let result = if failed { Err("boom".to_string()) } else { Ok(json!({ "threads": [] })) };
            inject(&mut app, DapBody::Response { tag, result });
            in_frames(&mut app);
            app.perform(Action::Debug(DebugAction::ChooseThread));
            assert_eq!(last(&app), (Level::Info, "No threads to choose from".to_string()), "failed {failed}");
            assert!(app.menu.is_none(), "failed {failed}");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    // ---- scopes and variables (yman 430)

    /// `assert_quiet` twice. The tick sends breakpoints before it asks for variables, so one call would pass with a
    /// `scopes` request queued right behind the breakpoint's; the second call finds it first.
    async fn quiet_twice(app: &mut App, fake: &mut FakeAdapter, name: &str) {
        assert_quiet(app, fake, &format!("a-{name}")).await;
        assert_quiet(app, fake, &format!("b-{name}")).await;
    }

    /// What gdb answers `scopes` with in `add`.
    fn gdb_scopes() -> Value {
        json!({"scopes": [
            {"name": "Arguments", "presentationHint": "arguments", "variablesReference": 1, "expensive": false},
            {"name": "Locals", "presentationHint": "locals", "variablesReference": 2, "expensive": false},
            {"name": "Registers", "presentationHint": "registers", "variablesReference": 3, "namedVariables": 59, "expensive": false}]})
    }

    fn gdb_children(reference: i64) -> Value {
        match reference {
            1 => json!({"variables": [
                {"name": "a", "value": "1", "type": "int", "variablesReference": 0},
                {"name": "b", "value": "2", "type": "int", "variablesReference": 0}]}),
            2 => json!({"variables": [
                {"name": "p", "value": "", "type": "struct point", "variablesReference": 5, "namedVariables": 4},
                {"name": "arr", "value": "", "type": "int [3]", "variablesReference": 6, "indexedVariables": 3}]}),
            _ => json!({"variables": []}),
        }
    }

    /// The Variables tab up with the Debug window focused.
    fn in_vars(app: &mut App) {
        app.focus.set(PanelId::Debug);
        app.debug_panel.set_tab(DebugTab::Variables);
    }

    /// `paused_in_two` with the Variables tab up, nothing asked yet.
    async fn vars_paused(name: &str) -> (App, PathBuf, FakeAdapter, PathBuf) {
        let (mut app, dir, fake, _a, c) = paused_in_two(name).await;
        in_vars(&mut app);
        (app, dir, fake, c)
    }

    /// The tick asks `scopes`, gdb answers, the two open scopes are read: rows Arguments, a, b, Locals, p, arr, Registers.
    async fn read_vars(app: &mut App, fake: &mut FakeAdapter) {
        app.debug_sync_vars();
        let req = fake.recv("scopes").await;
        fake.respond(&req, gdb_scopes());
        pump_until(app, |a| a.debug_panel.var_count() == 3).await;
        let refs = answer_scopes(fake, gdb_children).await;
        assert_eq!(refs, [1, 2], "Registers (3) stays closed");
        pump_until(app, |a| a.debug_panel.var_count() == 7).await;
    }

    fn var_rows(app: &mut App) -> Vec<String> {
        app.debug_panel.var_rows()
    }

    /// Selects the row whose text starts with `name` after its marker, by keys.
    fn var_go_to(app: &mut App, name: &str) {
        let rows = var_rows(app);
        let at = rows.iter().position(|r| r.trim_start().trim_start_matches(['▾', '▸']).trim_start().starts_with(name)).expect(name);
        press(app, KeyCode::Home);
        for _ in 0..at {
            press(app, KeyCode::Down);
        }
    }

    #[tokio::test]
    async fn the_tab_asks_scopes_of_the_selected_frame() {
        let (mut app, dir, mut fake, _c) = vars_paused("vars-scopes").await;
        app.debug_sync_vars();
        let req = fake.recv("scopes").await;
        assert_eq!(req["arguments"], json!({"frameId": 0}), "frame id 0 is a frame");
        // Frames tab: Down chooses `main` (id 1); back on Variables the new frame is asked.
        in_frames(&mut app);
        press(&mut app, KeyCode::Down);
        in_vars(&mut app);
        app.debug_sync_vars();
        let req = fake.recv("scopes").await;
        assert_eq!(req["arguments"], json!({"frameId": 1}));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn every_entry_that_moves_the_selection_reads_the_right_frame() {
        // The stop's own StackTrace answer.
        let (mut app, dir, mut fakes) = setup("vars-entry-stop", Order::LaunchEarly);
        let c = load(&mut app, "c.log", TWELVE);
        let _ = six(&mut app);
        let (mut fake, _) = running(&mut app, &mut fakes).await;
        in_vars(&mut app);
        app.debug_sync_vars();
        let frames = vec![frame_at(10, "add", &c, 4), frame_at(11, "main", &c, 9)];
        stop_listed(&mut app, &mut fake, 7, frames, json!([{"id": 7, "name": "t"}, {"id": 4, "name": "u"}])).await;
        app.debug_sync_vars();
        assert_eq!(fake.recv("scopes").await["arguments"], json!({"frameId": 10}), "row 0 of the stop's stack");
        let _ = std::fs::remove_dir_all(&dir);
        // A chosen thread's stack.
        let (mut app, dir, mut fake, _a, c) = paused_in_two("vars-entry-thread").await;
        in_vars(&mut app);
        app.debug_sync_vars();
        assert_eq!(fake.recv("scopes").await["arguments"], json!({"frameId": 0}));
        app.perform(Action::Debug(DebugAction::SelectThread(4)));
        app.debug_sync_vars();
        let ask = fake.recv("stackTrace").await;
        let seq = app.debug_panel.selection_seq();
        inject_frames(&mut app, 4, seq, Ok(json!([frame_at(20, "x", &c, 6), frame_at(21, "y", &c, 8)])));
        drop(ask);
        app.debug_sync_vars();
        assert_eq!(fake.recv("scopes").await["arguments"], json!({"frameId": 20}));
        let _ = std::fs::remove_dir_all(&dir);
        // Alt+F10 back to row 0.
        let (mut app, dir, mut fake, _a, _c) = paused_in_two("vars-entry-alt-f10").await;
        in_frames(&mut app);
        press(&mut app, KeyCode::Down);
        in_vars(&mut app);
        app.debug_sync_vars();
        assert_eq!(fake.recv("scopes").await["arguments"], json!({"frameId": 1}));
        app.handle_key(key(KeyCode::F(10), KeyModifiers::ALT));
        app.debug_sync_vars();
        assert_eq!(fake.recv("scopes").await["arguments"], json!({"frameId": 0}), "row 0 again");
        let _ = std::fs::remove_dir_all(&dir);
        // Alt+F10 with row 0 selected moves nothing, and Enter on Frames chooses nothing new: no second request.
        let (mut app, dir, mut fake, _a, _c) = paused_in_two("vars-entry-enter").await;
        in_vars(&mut app);
        app.debug_sync_vars();
        assert_eq!(fake.recv("scopes").await["arguments"], json!({"frameId": 0}));
        in_frames(&mut app);
        press(&mut app, KeyCode::Enter);
        in_vars(&mut app);
        app.debug_sync_vars();
        quiet_twice(&mut app, &mut fake, "q-enter.log").await;
        app.handle_key(key(KeyCode::F(10), KeyModifiers::ALT));
        in_vars(&mut app);
        quiet_twice(&mut app, &mut fake, "q-alt-f10.log").await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_stop_without_a_source_shows_the_first_frame_with_one() {
        let (mut app, dir, mut fakes) = setup("stop-first-source", Order::LaunchEarly);
        let c = load(&mut app, "c.log", TWELVE);
        let _ = six(&mut app);
        let (mut fake, _) = running(&mut app, &mut fakes).await;
        in_vars(&mut app);
        app.debug_sync_vars();
        let frames = vec![
            json!({"id": 30, "name": "__cxa_throw", "line": 0, "column": 0}),
            frame_at(31, "depth", &c, 5),
            frame_at(32, "main", &c, 12),
        ];
        stop_listed(&mut app, &mut fake, 7, frames, json!([{"id": 7, "name": "t"}])).await;
        pump_until(&mut app, |x| point(x).is_some()).await;
        assert_eq!(point(&app), Some((c.clone(), 4)));
        assert_eq!(app.editor.active_path(), Some(c.as_path()), "the stop opened the chosen frame's file over a.log");
        assert!(app.debug_stop_stands(), "choosing the stop row is not a user choice: the selection seq stays");
        assert_eq!(names(&app), ["__cxa_throw", "depth", "main"], "the adapter's order is kept");
        assert_eq!(app.debug_panel.selected_frame().unwrap().id, 31);
        assert_eq!(selected(&app), None, "the stop row is the point, so no frame line mark");
        assert_eq!(caret(&app), 4);
        assert!(texts(&app).iter().all(|t| !t.starts_with("Paused in")), "{:?}", texts(&app));
        app.debug_sync_vars();
        assert_eq!(fake.recv("scopes").await["arguments"], json!({"frameId": 31}));
        // Alt+F10 returns to the stop row.
        in_frames(&mut app);
        press(&mut app, KeyCode::Up);
        assert_eq!(app.debug_panel.selected_frame().unwrap().id, 30);
        assert_eq!(selected(&app), None, "a row without a file moves nothing");
        app.handle_key(key(KeyCode::F(10), KeyModifiers::ALT));
        assert_eq!(app.debug_panel.selected_frame().unwrap().id, 31);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_stop_with_no_source_anywhere_toasts_the_top_frame() {
        let (mut app, dir, mut fakes) = setup("stop-no-source-anywhere", Order::LaunchEarly);
        let _ = six(&mut app);
        let (mut fake, _) = running(&mut app, &mut fakes).await;
        let frames = vec![
            json!({"id": 0, "name": "_start", "line": 0}),
            json!({"id": 1, "name": "__libc_start_main", "line": 0, "source": {"name": "x"}}),
        ];
        stop_listed(&mut app, &mut fake, 7, frames, json!([{"id": 7, "name": "t"}])).await;
        let toast = (Level::Info, "Paused in _start, no source".to_string());
        pump_until(&mut app, |x| x.notifications.iter().any(|n| (n.level, n.text.clone()) == toast)).await;
        assert_eq!(last(&app), toast);
        assert_eq!(point(&app), None);
        assert_eq!(app.debug_panel.selected_frame().unwrap().id, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn no_scopes_on_another_tab_hidden_or_covered() {
        let (mut app, dir, mut fake, _a, _c) = paused_in_two("vars-quiet").await;
        assert_eq!(app.debug_panel.tab(), DebugTab::Console);
        quiet_twice(&mut app, &mut fake, "q-console.log").await;
        in_frames(&mut app);
        quiet_twice(&mut app, &mut fake, "q-frames.log").await;
        app.debug_panel.set_tab(DebugTab::Variables);
        app.layout.hide(ToolWindowId::Debug);
        quiet_twice(&mut app, &mut fake, "q-hidden.log").await;
        app.layout.show(ToolWindowId::Debug);
        app.layout.toggle_maximize(ToolWindowId::Project);
        assert_eq!(app.layout.maximized_window(), Some(ToolWindowId::Project), "the other window covers it");
        assert!(app.layout.is_visible(ToolWindowId::Debug));
        quiet_twice(&mut app, &mut fake, "q-covered.log").await;
        app.layout.toggle_maximize(ToolWindowId::Project);
        app.debug_sync_vars();
        assert_eq!(fake.recv("scopes").await["arguments"], json!({"frameId": 0}), "shown again: asked once");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn the_scopes_answer_fills_and_opens_by_hint() {
        let (mut app, dir, mut fake, _c) = vars_paused("vars-fill").await;
        read_vars(&mut app, &mut fake).await;
        assert_eq!(
            var_rows(&mut app),
            ["▾ Arguments", "    a = 1  int", "    b = 2  int", "▾ Locals", "  ▸ p  struct point", "  ▸ arr  int [3]", "▸ Registers"]
        );
        assert!(drawn(&mut app).contains("Registers"));
        assert!(texts(&app).iter().all(|t| !t.contains("read")), "{:?}", texts(&app));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn an_expensive_scope_stays_closed_until_asked() {
        let (mut app, dir, mut fake, _c) = vars_paused("vars-expensive").await;
        app.debug_sync_vars();
        let req = fake.recv("scopes").await;
        let body = json!({"scopes": [{"name": "Locals", "presentationHint": "locals", "variablesReference": 2, "expensive": true}]});
        fake.respond(&req, body);
        pump_until(&mut app, |a| a.debug_panel.var_count() == 1).await;
        quiet_twice(&mut app, &mut fake, "q-expensive.log").await;
        in_vars(&mut app);
        assert_eq!(var_rows(&mut app), ["▸ Locals"]);
        press(&mut app, KeyCode::Right);
        app.debug_sync_vars();
        assert_eq!(fake.recv("variables").await["arguments"], json!({"variablesReference": 2}), "Right asks");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn expanding_asks_with_the_reference_not_the_node() {
        let (mut app, dir, mut fake, _c) = vars_paused("vars-reference").await;
        app.debug_sync_vars();
        let req = fake.recv("scopes").await;
        fake.respond(&req, gdb_scopes());
        pump_until(&mut app, |a| a.debug_panel.var_count() == 3).await;
        for (want, rows) in [(1, 5), (2, 6)] {
            let req = fake.recv("variables").await;
            let reference = req["arguments"]["variablesReference"].as_i64().unwrap();
            assert_eq!(reference, want);
            let body = if reference == 2 {
                json!({"variables": [{"name": "p", "value": "", "type": "struct point", "variablesReference": 77}]})
            } else {
                gdb_children(1)
            };
            fake.respond(&req, body);
            pump_until(&mut app, |a| a.debug_panel.var_count() == rows).await;
        }
        var_go_to(&mut app, "p");
        press(&mut app, KeyCode::Right);
        app.debug_sync_vars();
        let req = fake.recv("variables").await;
        assert_eq!(req["arguments"], json!({"variablesReference": 77}), "p is node 4 and reference 77");
        fake.respond(&req, json!({"variables": [{"name": "x", "value": "1", "type": "int", "variablesReference": 0}]}));
        pump_until(&mut app, |a| a.debug_panel.var_count() == 7).await;
        assert!(var_rows(&mut app).contains(&"      x = 1  int".to_string()), "{:?}", var_rows(&mut app));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn an_old_reference_error_shows_nothing_and_raises_no_toast() {
        let (mut app, dir, mut fake, _c) = vars_paused("vars-old-reference").await;
        read_vars(&mut app, &mut fake).await;
        var_go_to(&mut app, "Registers");
        press(&mut app, KeyCode::Right);
        app.debug_sync_vars();
        let req = fake.recv("variables").await;
        assert_eq!(req["arguments"]["variablesReference"], 3);
        let before = texts(&app);
        press(&mut app, F8);
        pump_until(&mut app, |a| a.debug.phase() == Some(Phase::Running) && a.debug_panel.var_count() == 0).await;
        fake.respond_error(&req, "list index out of range");
        let next = fake.recv("next").await;
        fake.respond(&next, Value::Null);
        // The error was on the wire before the next stop; this stop's frames are read, and the tree starts clean.
        let c = app.editor.active_path().map(Path::to_path_buf).unwrap();
        stop_listed(&mut app, &mut fake, 7, vec![frame_at(0, "add", &c, 5)], json!([{"id": 7, "name": "t"}])).await;
        assert_eq!(texts(&app), before, "no toast");
        assert!(var_rows(&mut app).is_empty());
        assert!(!drawn(&mut app).contains("could not read") && !drawn(&mut app).contains("Could not read"), "{}", drawn(&mut app));
        read_vars(&mut app, &mut fake).await;
        assert!(var_rows(&mut app).iter().all(|r| !r.contains("could not read")), "{:?}", var_rows(&mut app));
        assert_eq!(texts(&app), before);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn scopes_tag(app: &App, seq: u64) -> DapTag {
        DapTag { epoch: epoch_of(app), kind: TagKind::Scopes { seq } }
    }

    fn vars_tag(app: &App, node: usize, seq: u64) -> DapTag {
        DapTag { epoch: epoch_of(app), kind: TagKind::Variables { node, seq } }
    }

    #[tokio::test]
    async fn an_answer_of_an_older_selection_is_dropped() {
        // Scopes, asked and not answered.
        let (mut app, dir, mut fake, _c) = vars_paused("vars-older-scopes").await;
        app.debug_sync_vars();
        let _ = fake.recv("scopes").await;
        let (seq, before) = (app.debug_panel.selection_seq(), texts(&app));
        let tag = scopes_tag(&app, seq - 1);
        inject(&mut app, DapBody::Response { tag, result: Ok(gdb_scopes()) });
        assert!(var_rows(&mut app).is_empty(), "an older frame's scopes build nothing");
        let tag = scopes_tag(&app, seq - 1);
        inject(&mut app, DapBody::Response { tag, result: Err("list index out of range".into()) });
        let text = drawn(&mut app);
        assert!(text.contains("Reading the variables…") && !text.contains("Could not read"), "{text}");
        assert_eq!(texts(&app), before);
        // The control: the current seq's answer builds the tree.
        let tag = scopes_tag(&app, seq);
        inject(&mut app, DapBody::Response { tag, result: Ok(gdb_scopes()) });
        assert_eq!(var_rows(&mut app).len(), 3);
        let _ = std::fs::remove_dir_all(&dir);
        // Variables, with the node and the reference number the new tree has too (gdb reuses them).
        let (mut app, dir, mut fake, _c) = vars_paused("vars-older-variables").await;
        read_vars(&mut app, &mut fake).await;
        var_go_to(&mut app, "Registers");
        press(&mut app, KeyCode::Right);
        let (seq, before) = (app.debug_panel.selection_seq(), texts(&app));
        let rows = var_rows(&mut app);
        let ok = Ok(json!({"variables": [{"name": "stale", "value": "9", "type": "int", "variablesReference": 0}]}));
        let tag = vars_tag(&app, 2, seq - 1);
        inject(&mut app, DapBody::Response { tag, result: ok.clone() });
        assert_eq!(var_rows(&mut app), rows, "an older tree's children are not this tree's");
        let tag = vars_tag(&app, 2, seq - 1);
        inject(&mut app, DapBody::Response { tag, result: Err("list index out of range".into()) });
        assert_eq!(var_rows(&mut app), rows);
        assert_eq!(texts(&app), before);
        // The control.
        let tag = vars_tag(&app, 2, seq);
        inject(&mut app, DapBody::Response { tag, result: ok });
        assert!(var_rows(&mut app).iter().any(|r| r.contains("stale = 9")), "{:?}", var_rows(&mut app));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn answers_apply_only_while_suspended() {
        let (mut app, dir, mut fake, _c) = vars_paused("vars-stopping").await;
        read_vars(&mut app, &mut fake).await;
        var_go_to(&mut app, "Registers");
        press(&mut app, KeyCode::Right);
        let rows = var_rows(&mut app);
        let before = texts(&app);
        app.perform(Action::Debug(DebugAction::Stop));
        pump_until(&mut app, |a| a.debug.phase() == Some(Phase::Stopping)).await;
        let seq = app.debug_panel.selection_seq();
        let ok = Ok(json!({"variables": [{"name": "late", "value": "9", "type": "int", "variablesReference": 0}]}));
        let tag = vars_tag(&app, 2, seq);
        inject(&mut app, DapBody::Response { tag, result: ok });
        assert_eq!(var_rows(&mut app), rows, "Stop does not change the seq, so only the phase drops this");
        let tag = vars_tag(&app, 2, seq);
        inject(&mut app, DapBody::Response { tag, result: Err("not available".into()) });
        assert_eq!(var_rows(&mut app), rows);
        let tag = scopes_tag(&app, seq);
        inject(&mut app, DapBody::Response { tag, result: Err("not available".into()) });
        assert_eq!(texts(&app), before);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_failure_in_the_same_stop_stays_on_its_row() {
        let (mut app, dir, mut fake, _c) = vars_paused("vars-failure").await;
        read_vars(&mut app, &mut fake).await;
        var_go_to(&mut app, "Registers");
        press(&mut app, KeyCode::Right);
        app.debug_sync_vars();
        let _ = fake.recv("variables").await;
        let (seq, before) = (app.debug_panel.selection_seq(), texts(&app));
        let tag = vars_tag(&app, 2, seq);
        inject(&mut app, DapBody::Response { tag, result: Err("timed out".into()) });
        assert_eq!(var_rows(&mut app).last().map(String::as_str), Some("▸ Registers  could not read: timed out"));
        assert_eq!(texts(&app), before, "no toast");
        assert!(drawn(&mut app).contains("could not read: timed out"));
        press(&mut app, KeyCode::Right);
        app.debug_sync_vars();
        assert_eq!(fake.recv("variables").await["arguments"]["variablesReference"], 3, "Right asks again");
        let _ = std::fs::remove_dir_all(&dir);
        // The scopes failing: the hint, and not asked again by the tick.
        let (mut app, dir, mut fake, _c) = vars_paused("vars-scopes-failure").await;
        app.debug_sync_vars();
        let _ = fake.recv("scopes").await;
        let (seq, before) = (app.debug_panel.selection_seq(), texts(&app));
        let tag = scopes_tag(&app, seq);
        inject(&mut app, DapBody::Response { tag, result: Err("boom".into()) });
        assert!(drawn(&mut app).contains("Could not read the variables: boom"));
        assert_eq!(texts(&app), before, "no toast");
        app.debug_sync_vars();
        quiet_twice(&mut app, &mut fake, "q-scopes-failure.log").await;
        // A frame choice asks again.
        in_frames(&mut app);
        press(&mut app, KeyCode::Down);
        in_vars(&mut app);
        app.debug_sync_vars();
        assert_eq!(fake.recv("scopes").await["arguments"], json!({"frameId": 1}));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn what_clears_the_tree() {
        for what in ["step", "continued", "end", "start", "root", "frame", "thread"] {
            let (mut app, dir, mut fake, _c) = vars_paused(&format!("vars-clear-{what}")).await;
            app.debug_sync_vars();
            let req = fake.recv("scopes").await;
            let body = json!({"scopes": [{"name": "Locals", "presentationHint": "locals", "variablesReference": 2}]});
            fake.respond(&req, body);
            pump_until(&mut app, |a| a.debug_panel.var_count() == 1).await;
            let hint = match what {
                "step" => {
                    press(&mut app, F8);
                    "Variables show while the program is paused"
                }
                "continued" => {
                    fake.event("continued", json!({"threadId": 7}));
                    "Variables show while the program is paused"
                }
                "end" => {
                    app.perform(Action::Debug(DebugAction::Stop));
                    dap_until(&mut app, gone).await;
                    "Variables show while the program is paused"
                }
                "start" => {
                    app.perform(Action::Debug(DebugAction::Start));
                    "Variables show while the program is paused"
                }
                "root" => {
                    app.debug_root_changed();
                    "Shift+F9 starts the selected configuration"
                }
                "frame" => {
                    in_frames(&mut app);
                    press(&mut app, KeyCode::Down);
                    in_vars(&mut app);
                    "Reading the variables…"
                }
                _ => {
                    app.perform(Action::Debug(DebugAction::SelectThread(4)));
                    "Reading the variables…"
                }
            };
            if matches!(what, "step" | "continued") {
                pump_until(&mut app, |a| a.debug.phase() == Some(Phase::Running) && a.debug_panel.var_count() == 0).await;
            }
            assert!(var_rows(&mut app).is_empty(), "{what}: {:?}", var_rows(&mut app));
            assert!(drawn(&mut app).contains(hint), "{what}: {}", drawn(&mut app));
            if matches!(what, "step" | "continued") {
                // A new stop: the scopes are asked once more.
                let c = app.editor.active_path().map(Path::to_path_buf).unwrap();
                stop_listed(&mut app, &mut fake, 7, vec![frame_at(3, "add", &c, 5)], json!([{"id": 7, "name": "t"}])).await;
                app.debug_sync_vars();
                assert_eq!(fake.recv("scopes").await["arguments"], json!({"frameId": 3}), "{what}");
            }
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[tokio::test]
    async fn no_ask_while_stopping() {
        let (mut app, dir, _fake, _c) = vars_paused("vars-no-ask-stopping").await;
        app.perform(Action::Debug(DebugAction::Stop));
        pump_until(&mut app, |a| a.debug.phase() == Some(Phase::Stopping)).await;
        app.debug_sync_vars();
        assert!(app.debug_panel.scopes_wanted().is_some(), "the tick asked nothing: the tab is still waiting to ask");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn untrusted_text_is_one_line_clean_and_capped() {
        let dirty = "a\u{1b}[31mb\nc";
        assert_eq!(var_text(dirty), "ab c");
        let item = var_item(&Variable {
            name: dirty.into(),
            value: dirty.into(),
            ty: dirty.into(),
            variables_reference: 4,
            indexed_variables: 9,
            named_variables: 0,
        });
        assert_eq!(
            (item.name.as_str(), item.value.as_str(), item.ty.as_str(), item.reference, item.children),
            ("ab c", "ab c", "ab c", 4, 9)
        );
        let scope = var_item_of_scope(&Scope { name: dirty.into(), variables_reference: 3, ..Scope::default() });
        assert_eq!((scope.name.as_str(), scope.value.as_str(), scope.reference), ("ab c", "", 3));
        let huge = "x".repeat(100_000);
        let cut = var_text(&huge);
        assert_eq!(cut.chars().count(), MAX_TEXT + 1);
        assert!(cut.ends_with('…') && cut.starts_with("xxx"));
        assert_eq!(var_text(&"y".repeat(MAX_TEXT)), "y".repeat(MAX_TEXT), "at the limit nothing is cut");
        assert_eq!(var_text(&"y".repeat(MAX_TEXT + 1)).chars().count(), MAX_TEXT + 1);
        // A cut inside a multi-byte character cannot panic.
        for unit in ["é", "日", "😀"] {
            let cut = var_text(&unit.repeat(3000));
            assert_eq!(cut.chars().count(), MAX_TEXT + 1, "{unit}");
        }
        // The value of a huge variable shown whole would not fit on any row.
        assert!(var_item(&Variable { value: huge, ..Variable::default() }).value.chars().count() <= MAX_TEXT + 1);
    }

    /// `paused_in_two`'s session reads Locals with one big array, `arr` (reference 6, `indexed` and `named` children), and answers.
    /// `trusted` is what `Live::trusted_paging` holds when the user opens `arr`.
    async fn paging_case_with(name: &str, c: Value, trusted: bool, indexed: i64, named: i64) -> (App, PathBuf, FakeAdapter, Option<Value>) {
        let (mut app, dir, mut fake, _a, _c) = paused_in_two_with(name, c).await;
        app.debug.session.as_mut().unwrap().trusted_paging = trusted;
        in_vars(&mut app);
        app.debug_sync_vars();
        let req = fake.recv("scopes").await;
        let body = json!({"scopes": [{"name": "Locals", "presentationHint": "locals", "variablesReference": 2}]});
        fake.respond(&req, body);
        pump_until(&mut app, |a| a.debug_panel.var_count() == 1).await;
        let req = fake.recv("variables").await;
        let children = json!({"variables": [{"name": "arr", "value": "", "type": "int []", "variablesReference": 6, "indexedVariables": indexed, "namedVariables": named}]});
        fake.respond(&req, children);
        pump_until(&mut app, |a| a.debug_panel.var_count() == 2).await;
        var_go_to(&mut app, "arr");
        press(&mut app, KeyCode::Right);
        app.debug_sync_vars();
        let sent = if var_rows(&mut app).last().is_some_and(|r| r.contains("too many elements")) {
            None
        } else {
            Some(fake.recv("variables").await)
        };
        (app, dir, fake, sent)
    }

    /// The `arguments` of the request `paging_case` saw.
    fn sent_args(sent: &Option<Value>) -> Option<Value> {
        sent.as_ref().map(|r| r["arguments"].clone())
    }

    async fn paging_case(name: &str, trusted: bool, indexed: i64, named: i64) -> (App, PathBuf, FakeAdapter, Option<Value>) {
        paging_case_with(name, caps(), trusted, indexed, named).await
    }

    #[tokio::test]
    async fn a_page_goes_by_the_hint_and_the_refusal_by_the_adapter() {
        let page = Some(json!({"variablesReference": 6, "start": 0, "count": 1000}));
        let whole = Some(json!({"variablesReference": 6}));
        // (label, trusted, indexed, expected `variables` arguments; None is a refusal on the row)
        let cases: [(&str, bool, i64, Option<Value>); 12] = [
            ("untrusted 5000", false, 5000, page.clone()),
            ("untrusted 1000", false, 1000, whole.clone()),
            ("untrusted 1001", false, 1001, page.clone()),
            ("trusted 1000", true, 1000, whole.clone()),
            ("trusted 1001", true, 1001, page.clone()),
            ("untrusted 500", false, 500, whole.clone()),
            ("no hint, trusted", true, 0, whole.clone()),
            ("untrusted 100000", false, 100_000, page.clone()),
            ("untrusted 100001", false, 100_001, None),
            ("untrusted 200000", false, 200_000, None),
            ("trusted 200000", true, 200_000, page.clone()),
            ("trusted 2000000", true, 2_000_000, page.clone()),
        ];
        // Every row runs, so a failure names all the rows that are wrong.
        let mut wrong = Vec::new();
        for (i, (label, trusted, indexed, want)) in cases.into_iter().enumerate() {
            let (mut app, dir, mut fake, sent) = paging_case(&format!("vars-page-{i}"), trusted, indexed, 0).await;
            if sent_args(&sent) != want {
                wrong.push((label, sent_args(&sent)));
            } else if want.is_none() {
                let row = format!("  ▸ arr  could not read: too many elements ({indexed})");
                assert_eq!(var_rows(&mut app).last().map(String::as_str), Some(row.as_str()), "{label}");
                let before = texts(&app);
                quiet_twice(&mut app, &mut fake, "q-refused.log").await;
                assert!(texts(&app).iter().all(|t| !t.contains("too many")) && texts(&app).len() == before.len(), "{label}: no toast");
            }
            let _ = std::fs::remove_dir_all(dir);
        }
        assert!(wrong.is_empty(), "{wrong:?}");
        // What the adapter says of itself no longer counts: no capability tells that it honours `start` and `count`.
        let mut c = caps();
        c["supportsVariablePaging"] = json!(true);
        let (mut app, dir, _fake, sent) = paging_case_with("vars-page-claim", c, false, 200_000, 0).await;
        assert!(sent.is_none(), "the adapter's word");
        assert_eq!(var_rows(&mut app).last().map(String::as_str), Some("  ▸ arr  could not read: too many elements (200000)"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn named_children_count_with_the_indexed() {
        // 60 000 indexed and 60 000 named are 120 000 children: over the limit although neither is.
        let (mut app, dir, _fake, sent) = paging_case("vars-named-refuse", false, 60_000, 60_000).await;
        assert!(sent.is_none(), "refused");
        assert_eq!(var_rows(&mut app).last().map(String::as_str), Some("  ▸ arr  could not read: too many elements (120000)"));
        let _ = std::fs::remove_dir_all(dir);
        // Named alone (a pretty-printed map) is counted.
        let (mut app, dir, _fake, sent) = paging_case("vars-named-only", false, 0, 200_000).await;
        assert!(sent.is_none(), "refused");
        assert_eq!(var_rows(&mut app).last().map(String::as_str), Some("  ▸ arr  could not read: too many elements (200000)"));
        let _ = std::fs::remove_dir_all(dir);
        // 600 indexed and 600 named are over one page.
        let (_app, dir, _fake, sent) = paging_case("vars-named-page", false, 600, 600).await;
        assert_eq!(sent_args(&sent), Some(json!({"variablesReference": 6, "start": 0, "count": 1000})));
        let _ = std::fs::remove_dir_all(dir);
        // A `std::map` of 200 000 elements counts 400 000 rows (a key and a value each): paged under gdb.
        let (_app, dir, _fake, sent) = paging_case("vars-named-map", true, 0, 400_000).await;
        assert_eq!(sent_args(&sent), Some(json!({"variablesReference": 6, "start": 0, "count": 1000})));
        let _ = std::fs::remove_dir_all(dir);
    }

    fn leaves(n: usize) -> Value {
        let rows: Vec<Value> = (0..n).map(|i| json!({"name": i.to_string(), "value": "0", "type": "int"})).collect();
        json!({ "variables": rows })
    }

    #[tokio::test]
    async fn a_page_is_counted_from_the_hint() {
        let (mut app, dir, fake, sent) = paging_case("vars-page-count", false, 5000, 0).await;
        assert_eq!(sent_args(&sent), Some(json!({"variablesReference": 6, "start": 0, "count": 1000})));
        let req = sent.expect("asked");
        fake.respond(&req, leaves(1000));
        pump_until(&mut app, |a| a.debug_panel.var_count() > 2).await;
        assert_eq!(app.debug_panel.var_count(), 2 + 1000 + 1, "the page and the load-more row after it");
        let rows = var_rows(&mut app);
        let at = rows.iter().position(|r| r.contains("arr")).expect("arr row");
        assert!(rows[at].contains("first 1000 of 5000 shown"), "{}", rows[at]);
        assert!(rows[at + 1].trim_start().starts_with("0 = "), "the first child is element 0: {}", rows[at + 1]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn an_adapter_that_ignores_the_page_is_cut_to_one() {
        let (mut app, dir, mut fake, sent) = paging_case("vars-page-ignored", false, 5000, 0).await;
        assert_eq!(sent_args(&sent), Some(json!({"variablesReference": 6, "start": 0, "count": 1000})));
        let req = sent.expect("asked");
        fake.respond(&req, leaves(1500));
        pump_until(&mut app, |a| a.debug_panel.var_count() > 2).await;
        assert_eq!(app.debug_panel.var_count(), 2 + 1000, "the page is cut to 1000 rows");
        let arr = var_rows(&mut app).into_iter().find(|r| r.contains("arr")).expect("arr row");
        assert!(arr.contains("first 1000 of 5000 shown"), "{arr}");
        assert!(var_rows(&mut app).iter().all(|r| !r.contains("load")), "an answer that ignored count offers no row");
        assert_eq!(app.debug.phase(), Some(Phase::Suspended));
        let before = texts(&app);
        quiet_twice(&mut app, &mut fake, "q-ignored.log").await;
        assert_eq!(texts(&app).len(), before.len(), "no toast");
        let _ = std::fs::remove_dir_all(dir);
    }

    fn leaves_from(start: usize, n: usize) -> Value {
        let rows: Vec<Value> = (start..start + n).map(|i| json!({"name": i.to_string(), "value": i.to_string(), "type": "int"})).collect();
        json!({ "variables": rows })
    }

    /// `paging_case`'s session (untrusted) with the first page of `arr` (reference 6, node 1, hint `total`) answered:
    /// rows `0` to `999`, and the load-more row after them.
    async fn open_big(name: &str, total: i64) -> (App, PathBuf, FakeAdapter) {
        let (mut app, dir, fake, sent) = paging_case(name, false, total, 0).await;
        fake.respond(&sent.expect("asked"), leaves_from(0, 1000));
        pump_until(&mut app, |a| a.debug_panel.var_count() > 2).await;
        (app, dir, fake)
    }

    /// The selection on the load-more row, which is the last row of this fixture.
    fn to_row(app: &mut App) {
        press(app, KeyCode::End);
        let at = app.debug_panel.var_selected();
        assert!(at.starts_with("load 1000 more"), "the selection should be on the load-more row, it is on `{at}`");
    }

    /// Enter on the row, and the request it sends.
    async fn ask_page(app: &mut App, fake: &mut FakeAdapter) -> Value {
        to_row(app);
        press(app, KeyCode::Enter);
        app.debug_sync_vars();
        fake.recv("variables").await
    }

    #[tokio::test]
    async fn load_more_sends_the_next_page() {
        let (mut app, dir, mut fake) = open_big("vars-more-next", 5000).await;
        let before = texts(&app);
        let req = ask_page(&mut app, &mut fake).await;
        assert_eq!(req["arguments"], json!({"variablesReference": 6, "start": 1000, "count": 1000}));
        assert!(var_rows(&mut app).last().is_some_and(|r| r.contains("reading 1000 more")), "{:?}", var_rows(&mut app).last());
        fake.respond(&req, leaves_from(1000, 1000));
        pump_until(&mut app, |a| a.debug_panel.var_count() == 2 + 2000 + 1).await;
        let arr = var_rows(&mut app).into_iter().find(|r| r.contains("arr")).expect("arr row");
        assert!(arr.contains("first 2000 of 5000 shown"), "{arr}");
        assert!(app.debug_panel.var_selected().starts_with("1000 = "), "{}", app.debug_panel.var_selected());
        assert_eq!(texts(&app), before, "no toast");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn two_presses_send_one_page() {
        let (mut app, dir, mut fake) = open_big("vars-more-twice", 5000).await;
        to_row(&mut app);
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Enter);
        app.debug_sync_vars();
        let _ = fake.recv("variables").await;
        app.debug_sync_vars();
        quiet_twice(&mut app, &mut fake, "q-more-twice.log").await;
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_failed_later_page_stays_on_its_row() {
        let (mut app, dir, mut fake) = open_big("vars-more-failed", 5000).await;
        let before = texts(&app);
        let req = ask_page(&mut app, &mut fake).await;
        fake.respond_error(&req, "timed out");
        handle_next(&mut app, |m| matches!(m, AppMsg::Dap(_))).await;
        assert_eq!(var_rows(&mut app).last().map(String::as_str), Some("      load 1000 more  could not read: timed out"));
        assert_eq!(app.debug_panel.var_count(), 2 + 1000 + 1, "what is loaded stays");
        assert_eq!(app.debug.phase(), Some(Phase::Suspended));
        assert_eq!(texts(&app), before, "no toast");
        press(&mut app, KeyCode::Enter);
        app.debug_sync_vars();
        assert_eq!(fake.recv("variables").await["arguments"]["start"], 1000, "asks the same page again");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_stale_page_is_dropped() {
        let (mut app, dir, mut fake) = open_big("vars-more-stale", 5000).await;
        let _ = ask_page(&mut app, &mut fake).await;
        let old = app.debug_panel.selection_seq();
        // Another frame, and a new tree whose `arr` is node 1 again.
        in_frames(&mut app);
        press(&mut app, KeyCode::Down);
        in_vars(&mut app);
        assert!(app.debug_panel.selection_seq() > old);
        app.debug_sync_vars();
        let req = fake.recv("scopes").await;
        fake.respond(&req, json!({"scopes": [{"name": "Locals", "presentationHint": "locals", "variablesReference": 2}]}));
        pump_until(&mut app, |a| a.debug_panel.var_count() == 1).await;
        let req = fake.recv("variables").await;
        let arr = json!({"variables": [{"name": "arr", "value": "", "type": "int []", "variablesReference": 6, "indexedVariables": 5000}]});
        fake.respond(&req, arr);
        pump_until(&mut app, |a| a.debug_panel.var_count() == 2).await;
        // The new `arr` is asked and waiting, so only the seq tells an older tree's page from its own.
        var_go_to(&mut app, "arr");
        press(&mut app, KeyCode::Right);
        app.debug_sync_vars();
        let _ = fake.recv("variables").await;
        let (rows, before) = (var_rows(&mut app), texts(&app));
        let tag = vars_tag(&app, 1, old);
        inject(&mut app, DapBody::Response { tag, result: Ok(leaves_from(1000, 1000)) });
        assert_eq!(var_rows(&mut app), rows, "an older tree's page is not this tree's");
        let tag = vars_tag(&app, 1, old);
        inject(&mut app, DapBody::Response { tag, result: Err("list index out of range".into()) });
        assert_eq!(var_rows(&mut app), rows);
        assert_eq!(texts(&app), before, "no toast");
        // The control: the current seq's answer is applied.
        let tag = vars_tag(&app, 1, app.debug_panel.selection_seq());
        inject(&mut app, DapBody::Response { tag, result: Ok(leaves_from(0, 1000)) });
        assert_eq!(app.debug_panel.var_count(), 2 + 1000 + 1, "this tree's own answer is applied");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_step_with_a_page_out_starts_clean() {
        for late_first in [true, false] {
            let order = if late_first { "page first" } else { "stop first" };
            let (mut app, dir, mut fake) = open_big(&format!("vars-more-step-{late_first}"), 5000).await;
            let req = ask_page(&mut app, &mut fake).await;
            press(&mut app, F8);
            pump_until(&mut app, |a| a.debug.phase() == Some(Phase::Running) && a.debug_panel.var_count() == 0).await;
            let c = app.editor.active_path().map(Path::to_path_buf).unwrap();
            let frames = vec![frame_at(3, "add", &c, 5)];
            if late_first {
                fake.respond(&req, leaves_from(1000, 1000));
                stop_listed(&mut app, &mut fake, 7, frames, json!([{"id": 7, "name": "t"}])).await;
            } else {
                stop_listed(&mut app, &mut fake, 7, frames, json!([{"id": 7, "name": "t"}])).await;
                // The wire keeps the order, so the scopes answer below is handled after this one.
                fake.respond_error(&req, "list index out of range");
            }
            app.debug_sync_vars();
            let scopes = fake.recv("scopes").await;
            assert_eq!(scopes["arguments"], json!({"frameId": 3}), "{order}");
            fake.respond(&scopes, json!({"scopes": [{"name": "Locals", "presentationHint": "locals", "variablesReference": 2}]}));
            pump_until(&mut app, |a| a.debug_panel.var_count() == 1).await;
            let req = fake.recv("variables").await;
            let arr =
                json!({"variables": [{"name": "arr", "value": "", "type": "int []", "variablesReference": 6, "indexedVariables": 5000}]});
            fake.respond(&req, arr);
            pump_until(&mut app, |a| a.debug_panel.var_count() == 2).await;
            // `arr` was opened by hand, so it opens again, on its first page: no row of the old stop's pages.
            let req = fake.recv("variables").await;
            assert_eq!(req["arguments"], json!({"variablesReference": 6, "start": 0, "count": 1000}), "{order}");
            fake.respond(&req, leaves_from(0, 1000));
            pump_until(&mut app, |a| a.debug_panel.var_count() == 2 + 1000 + 1).await;
            let rows = var_rows(&mut app);
            assert_eq!(rows.get(1).map(String::as_str), Some("  ▾ arr  first 1000 of 5000 shown  int []"), "{order}: {:?}", rows.get(1));
            assert_eq!(rows.last().map(String::as_str), Some("      load 1000 more  4000 left"), "{order}");
            assert!(rows.iter().all(|r| !r.contains("could not read")), "{order}: {rows:?}");
            assert!(texts(&app).iter().all(|t| !t.contains("could not read")), "{order}: {:?}", texts(&app));
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    // ---- what stays open across stops (yman 433)

    /// What gdb answers `scopes` with at the second stop: the same names, other numbers.
    fn new_scopes() -> Value {
        json!({"scopes": [
            {"name": "Arguments", "presentationHint": "arguments", "variablesReference": 11, "expensive": false},
            {"name": "Locals", "presentationHint": "locals", "variablesReference": 12, "expensive": false},
            {"name": "Registers", "presentationHint": "registers", "variablesReference": 13, "namedVariables": 59, "expensive": false}]})
    }

    fn leaf(name: &str, value: &str) -> Value {
        json!({"name": name, "value": value, "type": "int", "variablesReference": 0})
    }

    /// The children at the first stop of what `reopened` opens: `p` (5) holds `x` and `inner` (7); at the second
    /// stop the numbers are 15 and 17.
    fn p_children(inner: i64) -> Value {
        json!({"variables": [leaf("x", "1"), {"name": "inner", "value": "", "type": "struct in", "variablesReference": inner, "namedVariables": 1}]})
    }

    fn new_children(reference: i64) -> Value {
        match reference {
            11 => gdb_children(1),
            12 => json!({"variables": [
                {"name": "p", "value": "", "type": "struct point", "variablesReference": 15, "namedVariables": 2},
                {"name": "arr", "value": "", "type": "int [3]", "variablesReference": 16, "indexedVariables": 3}]}),
            15 => p_children(17),
            17 => json!({"variables": [leaf("z", "9")]}),
            _ => json!({"variables": []}),
        }
    }

    /// `vars_paused`, the tree read (rows Arguments, a, b, Locals, p, arr, Registers), `p` opened by hand and answered
    /// with `x` and `inner`.
    async fn reopened(name: &str) -> (App, PathBuf, FakeAdapter, PathBuf) {
        let (mut app, dir, mut fake, c) = vars_paused(name).await;
        read_vars(&mut app, &mut fake).await;
        var_go_to(&mut app, "p");
        press(&mut app, KeyCode::Right);
        app.debug_sync_vars();
        let req = fake.recv("variables").await;
        assert_eq!(req["arguments"]["variablesReference"], 5);
        fake.respond(&req, p_children(7));
        pump_until(&mut app, |a| a.debug_panel.var_count() == 9).await;
        (app, dir, fake, c)
    }

    /// The next request with that command; the commands of the others it passed go to `seen`.
    async fn recv_noting(fake: &mut FakeAdapter, command: &str, seen: &mut Vec<String>) -> Value {
        loop {
            let m = fake.next().await;
            if m["type"] != "request" {
                continue;
            }
            if m["command"] == command {
                return m;
            }
            seen.push(m["command"].as_str().unwrap_or_default().to_owned());
        }
    }

    /// The step's `next` is answered and the program stops in `add` at `line` (1-based, unlike the stop before). The
    /// commands of any other request the client sent on the way: the stack and the thread list are expected.
    async fn step_stop(app: &mut App, fake: &mut FakeAdapter, c: &Path, line: i64) -> Vec<String> {
        let mut seen = Vec::new();
        let req = recv_noting(fake, "next", &mut seen).await;
        fake.respond(&req, json!({}));
        let before = epoch_of(app);
        fake.event("stopped", json!({"reason": "breakpoint", "threadId": 7}));
        // The stop is handled once `last_stop` is set again; the `next` answer alone also raises the epoch, and the
        // thread stays through `Running`.
        pump_until(app, |a| {
            epoch_of(a) > before && a.debug.session.as_ref().is_some_and(|l| l.last_stop.is_some()) && a.debug_panel.thread() == Some(7)
        })
        .await;
        for _ in 0..2 {
            let m = fake.next().await;
            match m["command"].as_str() {
                Some("stackTrace") => fake.respond(&m, json!({"stackFrames": [frame_at(0, "add", c, line)]})),
                Some("threads") => fake.respond(&m, json!({"threads": [{"id": 7, "name": "t"}]})),
                other => seen.push(other.unwrap_or_default().to_owned()),
            }
        }
        pump_until(app, |a| !a.debug_panel.threads().is_empty()).await;
        let want = (c.to_path_buf(), (line - 1) as usize);
        pump_until(app, |a| point(a).as_ref() == Some(&want)).await;
        seen
    }

    /// F8, and the stop that follows.
    async fn next_stop(app: &mut App, fake: &mut FakeAdapter, c: &Path, line: i64) {
        press(app, F8);
        step_stop(app, fake, c, line).await;
    }

    /// The tick asks `scopes` of the new stop and the answer is read, the two open scopes asked and answered. With
    /// `p` saved, the chain goes on by itself: its ask (15) is the next `variables` request, not yet answered.
    async fn read_new(app: &mut App, fake: &mut FakeAdapter) {
        app.debug_sync_vars();
        let req = fake.recv("scopes").await;
        fake.respond(&req, new_scopes());
        pump_until(app, |a| a.debug_panel.var_count() == 3).await;
        let refs = answer_scopes(fake, new_children).await;
        assert_eq!(refs, [11, 12], "never the first stop's 1 and 2");
        pump_until(app, |a| a.debug_panel.var_count() == 7).await;
    }

    /// The next `variables` request is answered from `children`; its reference.
    async fn answer_with(fake: &mut FakeAdapter, children: impl Fn(i64) -> Value) -> i64 {
        let req = fake.recv("variables").await;
        let reference = req["arguments"]["variablesReference"].as_i64().unwrap();
        fake.respond(&req, children(reference));
        reference
    }

    /// The next two `variables` requests are answered from `children`; their references, sorted.
    async fn answer_scopes(fake: &mut FakeAdapter, children: impl Fn(i64) -> Value) -> Vec<i64> {
        let mut refs = vec![answer_with(fake, &children).await, answer_with(fake, &children).await];
        refs.sort();
        refs
    }

    /// The next `variables` request is answered from `new_children`; its reference.
    async fn answer_next(fake: &mut FakeAdapter) -> i64 {
        answer_with(fake, new_children).await
    }

    /// The commands of the requests the client sends within a moment.
    /// Only for absence: a request later than the window is missed, so a caller that expects requests waits for each with `FakeAdapter::recv`.
    async fn sent_since(fake: &mut FakeAdapter) -> Vec<String> {
        let mut out = Vec::new();
        while let Ok(m) = tokio::time::timeout(std::time::Duration::from_millis(150), fake.next()).await {
            if m["type"] == "request" {
                out.push(m["command"].as_str().unwrap_or_default().to_owned());
            }
        }
        out
    }

    #[tokio::test]
    async fn a_stop_reopens_by_name_with_the_new_reference() {
        let (mut app, dir, mut fake, c) = reopened("reopen-name").await;
        let before = texts(&app);
        next_stop(&mut app, &mut fake, &c, 5).await;
        read_new(&mut app, &mut fake).await;
        app.debug_sync_vars();
        let req = fake.recv("variables").await;
        assert_eq!(req["arguments"]["variablesReference"], 15, "p's number at this stop, never 5");
        fake.respond(&req, new_children(15));
        pump_until(&mut app, |a| a.debug_panel.var_count() == 9).await;
        let rows = var_rows(&mut app);
        assert_eq!(rows[4], "  ▾ p  struct point", "{rows:?}");
        assert_eq!(rows[5], "      x = 1  int");
        assert!(rows[6].starts_with("    ▸ inner"), "{rows:?}");
        assert_eq!(texts(&app), before, "no toast");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_chain_does_not_wait_for_the_tick() {
        let (mut app, dir, mut fake, c) = reopened("reopen-chain").await;
        var_go_to(&mut app, "inner");
        press(&mut app, KeyCode::Right);
        app.debug_sync_vars();
        let req = fake.recv("variables").await;
        assert_eq!(req["arguments"]["variablesReference"], 7);
        fake.respond(&req, json!({"variables": [leaf("z", "9")]}));
        pump_until(&mut app, |a| a.debug_panel.var_count() == 10).await;
        next_stop(&mut app, &mut fake, &c, 5).await;
        // `read_new` calls `debug_sync_vars` once, for `scopes`. After that each answer asks the next level by itself.
        read_new(&mut app, &mut fake).await;
        assert_eq!(answer_next(&mut fake).await, 15);
        pump_until(&mut app, |a| a.debug_panel.var_count() == 9).await;
        assert_eq!(answer_next(&mut fake).await, 17, "inner, one level further");
        pump_until(&mut app, |a| a.debug_panel.var_count() == 10).await;
        let rows = var_rows(&mut app);
        assert!(rows[6].starts_with("    ▾ inner") && rows[7] == "        z = 9  int", "{rows:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn an_old_stops_answer_opens_nothing() {
        let (mut app, dir, mut fake, c) = reopened("reopen-old").await;
        let old = app.debug_panel.selection_seq();
        next_stop(&mut app, &mut fake, &c, 5).await;
        read_new(&mut app, &mut fake).await;
        assert_eq!(answer_next(&mut fake).await, 15);
        pump_until(&mut app, |a| a.debug_panel.var_count() == 9).await;
        let (rows, before) = (var_rows(&mut app), texts(&app));
        // The old stop's `p` answer: node 5 is `p` in this tree too, with a child that has a reference.
        let tag = vars_tag(&app, 5, old);
        let with_ref = json!({"variables": [{"name": "stale", "value": "9", "type": "struct", "variablesReference": 99}]});
        inject(&mut app, DapBody::Response { tag, result: Ok(with_ref) });
        let tag = vars_tag(&app, 5, old);
        inject(&mut app, DapBody::Response { tag, result: Err("list index out of range".into()) });
        assert_eq!(var_rows(&mut app), rows);
        assert_eq!(texts(&app), before);
        app.debug_sync_vars();
        let sent = sent_since(&mut fake).await;
        assert!(sent.is_empty(), "no ask came of it: {sent:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_step_mid_reopen_sends_no_further_level() {
        let (mut app, dir, mut fake, c) = reopened("reopen-step-mid").await;
        var_go_to(&mut app, "inner");
        press(&mut app, KeyCode::Right);
        app.debug_sync_vars();
        let req = fake.recv("variables").await;
        fake.respond(&req, json!({"variables": [leaf("z", "9")]}));
        pump_until(&mut app, |a| a.debug_panel.var_count() == 10).await;
        next_stop(&mut app, &mut fake, &c, 5).await;
        read_new(&mut app, &mut fake).await;
        let late = fake.recv("variables").await;
        assert_eq!(late["arguments"]["variablesReference"], 15, "p is out");
        press(&mut app, F8);
        pump_until(&mut app, |a| a.debug.phase() == Some(Phase::Running)).await;
        // gdb answers it anyway; `inner` (17) would be the next level.
        fake.respond(&late, new_children(15));
        let req = fake.recv("next").await;
        fake.respond(&req, json!({}));
        let sent = sent_since(&mut fake).await;
        assert!(sent.is_empty(), "no further level: {sent:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_stop_mid_reopen_keeps_the_paths() {
        let (mut app, dir, mut fake, c) = reopened("reopen-stop-mid").await;
        var_go_to(&mut app, "inner");
        press(&mut app, KeyCode::Right);
        app.debug_sync_vars();
        let req = fake.recv("variables").await;
        fake.respond(&req, json!({"variables": [leaf("z", "9")]}));
        pump_until(&mut app, |a| a.debug_panel.var_count() == 10).await;
        next_stop(&mut app, &mut fake, &c, 5).await;
        read_new(&mut app, &mut fake).await;
        let _late = fake.recv("variables").await;
        press(&mut app, F8);
        pump_until(&mut app, |a| a.debug.phase() == Some(Phase::Running)).await;
        step_stop(&mut app, &mut fake, &c, 6).await;
        read_new(&mut app, &mut fake).await;
        assert_eq!(answer_next(&mut fake).await, 15);
        pump_until(&mut app, |a| a.debug_panel.var_count() == 9).await;
        assert_eq!(answer_next(&mut fake).await, 17, "inner too: the cut chain lost nothing");
        pump_until(&mut app, |a| a.debug_panel.var_count() == 10).await;
        let rows = var_rows(&mut app);
        assert!(rows[4].starts_with("  ▾ p") && rows[6].starts_with("    ▾ inner"), "{rows:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_held_step_asks_nothing_for_a_tree_it_never_saw() {
        let (mut app, dir, mut fake, c) = reopened("reopen-held").await;
        for line in [5, 6, 7] {
            press(&mut app, F8);
            let seen = step_stop(&mut app, &mut fake, &c, line).await;
            assert!(seen.is_empty(), "line {line}: only the step's own requests: {seen:?}");
        }
        assert_eq!(app.debug_panel.var_count(), 0);
        let sent = sent_since(&mut fake).await;
        assert!(sent.is_empty(), "no tick, nothing asked: {sent:?}");
        press(&mut app, F8);
        step_stop(&mut app, &mut fake, &c, 8).await;
        read_new(&mut app, &mut fake).await;
        assert_eq!(answer_next(&mut fake).await, 15, "with a tick: scopes, Locals, p");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_hidden_window_reads_nothing_until_shown() {
        let (mut app, dir, mut fake, c) = reopened("reopen-hidden").await;
        let alt_f5 = key(KeyCode::F(5), KeyModifiers::ALT);
        app.handle_key(alt_f5);
        assert!(!app.layout.is_visible(ToolWindowId::Debug));
        press(&mut app, F8);
        step_stop(&mut app, &mut fake, &c, 5).await;
        app.debug_sync_vars();
        quiet_twice(&mut app, &mut fake, "q-reopen-hidden.log").await;
        app.handle_key(alt_f5);
        assert!(app.layout.is_visible(ToolWindowId::Debug));
        in_vars(&mut app);
        read_new(&mut app, &mut fake).await;
        assert_eq!(answer_next(&mut fake).await, 15);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_failed_reopen_stays_on_its_row() {
        let (mut app, dir, mut fake, c) = reopened("reopen-failed").await;
        let before = texts(&app);
        next_stop(&mut app, &mut fake, &c, 5).await;
        read_new(&mut app, &mut fake).await;
        let req = fake.recv("variables").await;
        assert_eq!(req["arguments"]["variablesReference"], 15);
        fake.respond_error(&req, "Cannot access memory");
        handle_next(&mut app, |m| matches!(m, AppMsg::Dap(_))).await;
        let rows = var_rows(&mut app);
        assert_eq!(rows[4], "  ▸ p  could not read: Cannot access memory", "{rows:?}");
        assert_eq!(texts(&app), before, "no toast");
        assert_eq!(app.debug.phase(), Some(Phase::Suspended));
        next_stop(&mut app, &mut fake, &c, 6).await;
        read_new(&mut app, &mut fake).await;
        assert_eq!(answer_next(&mut fake).await, 15, "the path stayed saved");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_big_printer_stays_closed_and_asks_nothing() {
        let (mut app, dir, mut fake, _a, c) = paused_in_two("reopen-printer").await;
        app.debug.session.as_mut().unwrap().trusted_paging = true;
        in_vars(&mut app);
        let only_locals =
            |reference: i64| json!({"scopes": [{"name": "Locals", "presentationHint": "locals", "variablesReference": reference}]});
        let map = |reference: i64| {
            json!({"variables": [{"name": "m", "value": "std::map with 200000 elements", "type": "std::map<int, int>",
                "variablesReference": reference, "indexedVariables": 400_000}]})
        };
        app.debug_sync_vars();
        let req = fake.recv("scopes").await;
        fake.respond(&req, only_locals(2));
        pump_until(&mut app, |a| a.debug_panel.var_count() == 1).await;
        let req = fake.recv("variables").await;
        fake.respond(&req, map(6));
        pump_until(&mut app, |a| a.debug_panel.var_count() == 2).await;
        var_go_to(&mut app, "m");
        press(&mut app, KeyCode::Right);
        app.debug_sync_vars();
        let req = fake.recv("variables").await;
        assert_eq!(req["arguments"], json!({"variablesReference": 6, "start": 0, "count": 1000}), "by hand, it works");
        fake.respond(&req, leaves_from(0, 1000));
        pump_until(&mut app, |a| a.debug_panel.var_count() > 2).await;
        next_stop(&mut app, &mut fake, &c, 5).await;
        app.debug_sync_vars();
        let req = fake.recv("scopes").await;
        fake.respond(&req, only_locals(12));
        pump_until(&mut app, |a| a.debug_panel.var_count() == 1).await;
        let req = fake.recv("variables").await;
        assert_eq!(req["arguments"]["variablesReference"], 12);
        fake.respond(&req, map(16));
        pump_until(&mut app, |a| a.debug_panel.var_count() == 2).await;
        let rows = var_rows(&mut app);
        assert!(rows[1].starts_with("▸ m") || rows[1].starts_with("  ▸ m"), "{rows:?}");
        quiet_twice(&mut app, &mut fake, "q-reopen-printer.log").await;
        in_vars(&mut app);
        var_go_to(&mut app, "m");
        press(&mut app, KeyCode::Right);
        app.debug_sync_vars();
        let req = fake.recv("variables").await;
        assert_eq!(req["arguments"], json!({"variablesReference": 16, "start": 0, "count": 1000}));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_big_array_reopens_on_its_first_page() {
        let (mut app, dir, mut fake) = open_big("reopen-array", 5000).await;
        let req = ask_page(&mut app, &mut fake).await;
        assert_eq!(req["arguments"]["start"], 1000);
        fake.respond(&req, leaves_from(1000, 1000));
        pump_until(&mut app, |a| a.debug_panel.var_count() == 2 + 2000 + 1).await;
        let c = app.editor.active_path().map(Path::to_path_buf).unwrap();
        next_stop(&mut app, &mut fake, &c, 5).await;
        app.debug_sync_vars();
        let req = fake.recv("scopes").await;
        fake.respond(&req, json!({"scopes": [{"name": "Locals", "presentationHint": "locals", "variablesReference": 12}]}));
        pump_until(&mut app, |a| a.debug_panel.var_count() == 1).await;
        let req = fake.recv("variables").await;
        let arr =
            json!({"variables": [{"name": "arr", "value": "", "type": "int []", "variablesReference": 16, "indexedVariables": 5000}]});
        fake.respond(&req, arr);
        pump_until(&mut app, |a| a.debug_panel.var_count() == 2).await;
        let req = fake.recv("variables").await;
        assert_eq!(req["arguments"], json!({"variablesReference": 16, "start": 0, "count": 1000}), "the first page only");
        fake.respond(&req, leaves_from(0, 1000));
        pump_until(&mut app, |a| a.debug_panel.var_count() == 2 + 1000 + 1).await;
        let rows = var_rows(&mut app);
        assert!(rows[1].starts_with("  ▾ arr  first 1000 of 5000 shown"), "{:?}", rows.get(1));
        app.debug_sync_vars();
        let sent = sent_since(&mut fake).await;
        assert!(sent.is_empty(), "no second page: {sent:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_shadowed_local_stays_closed() {
        let (mut app, dir, mut fake, c) = reopened("reopen-shadow").await;
        next_stop(&mut app, &mut fake, &c, 5).await;
        app.debug_sync_vars();
        let req = fake.recv("scopes").await;
        fake.respond(&req, new_scopes());
        pump_until(&mut app, |a| a.debug_panel.var_count() == 3).await;
        answer_scopes(&mut fake, |r| match r {
            12 => json!({"variables": [
                {"name": "p", "value": "", "type": "struct inner", "variablesReference": 15, "namedVariables": 2},
                {"name": "p #2", "value": "", "type": "struct point", "variablesReference": 18, "namedVariables": 2},
                {"name": "arr", "value": "", "type": "int [3]", "variablesReference": 16, "indexedVariables": 3}]}),
            r => new_children(r),
        })
        .await;
        pump_until(&mut app, |a| a.debug_panel.var_count() == 8).await;
        let rows = var_rows(&mut app);
        assert!(rows[4].starts_with("  ▸ p  ") && rows[5].starts_with("  ▸ p #2"), "both closed: {rows:?}");
        let sent = sent_since(&mut fake).await;
        assert!(sent.is_empty(), "p means the inner one here: {sent:?}");
        next_stop(&mut app, &mut fake, &c, 6).await;
        read_new(&mut app, &mut fake).await;
        assert_eq!(answer_next(&mut fake).await, 15, "p alone again: open");
        pump_until(&mut app, |a| a.debug_panel.var_count() == 9).await;
        assert!(var_rows(&mut app)[4].starts_with("  ▾ p"), "{:?}", var_rows(&mut app));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn stop_mid_reopen_is_silent() {
        let (mut app, dir, mut fake, c) = reopened("reopen-stopping").await;
        next_stop(&mut app, &mut fake, &c, 5).await;
        read_new(&mut app, &mut fake).await;
        let ask = fake.recv("variables").await;
        assert_eq!(ask["arguments"]["variablesReference"], 15, "a reopen ask is out");
        let (rows, before) = (var_rows(&mut app), texts(&app));
        app.perform(Action::Debug(DebugAction::Stop));
        pump_until(&mut app, |a| a.debug.phase() == Some(Phase::Stopping)).await;
        let _ = sent_since(&mut fake).await;
        let seq = app.debug_panel.selection_seq();
        let tag = vars_tag(&app, 5, seq);
        inject(&mut app, DapBody::Response { tag, result: Ok(new_children(15)) });
        let tag = vars_tag(&app, 5, seq);
        inject(&mut app, DapBody::Response { tag, result: Err("not available".into()) });
        assert_eq!(var_rows(&mut app), rows, "Stop does not change the seq, so only the phase drops these");
        assert_eq!(texts(&app), before);
        let sent = sent_since(&mut fake).await;
        assert!(sent.is_empty(), "nothing sent: {sent:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn stop_with_a_page_out_is_silent() {
        let (mut app, dir, mut fake) = open_big("vars-more-stopping", 5000).await;
        let _ = ask_page(&mut app, &mut fake).await;
        let rows = var_rows(&mut app);
        assert!(rows.last().is_some_and(|r| r.contains("reading 1000 more")), "{:?}", rows.last());
        let before = texts(&app);
        app.perform(Action::Debug(DebugAction::Stop));
        pump_until(&mut app, |a| a.debug.phase() == Some(Phase::Stopping)).await;
        let seq = app.debug_panel.selection_seq();
        let tag = vars_tag(&app, 1, seq);
        inject(&mut app, DapBody::Response { tag, result: Ok(leaves_from(1000, 1000)) });
        assert_eq!(var_rows(&mut app), rows, "Stop does not change the seq, so only the phase drops this");
        let tag = vars_tag(&app, 1, seq);
        inject(&mut app, DapBody::Response { tag, result: Err("not available".into()) });
        assert_eq!(var_rows(&mut app), rows);
        assert_eq!(texts(&app), before, "no toast");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn an_adapter_ignoring_start_ends_the_row() {
        let (mut app, dir, mut fake) = open_big("vars-more-ignores-start", 5000).await;
        let before = texts(&app);
        let req = ask_page(&mut app, &mut fake).await;
        fake.respond(&req, leaves_from(0, 1000));
        handle_next(&mut app, |m| matches!(m, AppMsg::Dap(_))).await;
        let rows = var_rows(&mut app);
        let zeros = rows.iter().filter(|r| r.trim_start().starts_with("0 = ")).count();
        assert_eq!((zeros, rows.len()), (1, 2 + 1000), "{zeros} rows named 0");
        let arr = rows.iter().find(|r| r.contains("arr")).expect("arr row");
        assert!(arr.contains("first 1000 of 5000 shown"), "the note stays true: {arr}");
        assert!(rows.iter().all(|r| !r.contains("load 1000")), "no row is offered");
        assert_eq!(texts(&app), before, "no toast");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn the_empty_page_past_the_end_ends_the_row() {
        let (mut app, dir, mut fake) = open_big("vars-more-empty", 5000).await;
        let before = texts(&app);
        let req = ask_page(&mut app, &mut fake).await;
        fake.respond(&req, json!({"variables": []}));
        handle_next(&mut app, |m| matches!(m, AppMsg::Dap(_))).await;
        let rows = var_rows(&mut app);
        assert_eq!(rows.len(), 2 + 1000);
        let arr = rows.iter().find(|r| r.contains("arr")).expect("arr row");
        assert!(!arr.contains("shown"), "no note at the end: {arr}");
        assert!(rows.iter().all(|r| !r.contains("load 1000")), "no row");
        assert!(app.debug_panel.var_selected().starts_with("999 = "), "{}", app.debug_panel.var_selected());
        assert_eq!(texts(&app), before, "no toast");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn only_gdb_is_trusted_with_paging() {
        use std::os::unix::fs::PermissionsExt;

        // A file of that name stands in for gdb, since the start looks for the program and the fake is what answers.
        let (mut app, dir) = test_app("trust-gdb");
        let program = dir.join("gdb");
        std::fs::write(&program, "").unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut fakes = with_fake_adapters(&mut app, caps(), Order::LaunchDeferred);
        let over = AdapterOverride { command: Some(vec![program.to_string_lossy().into_owned(), "-i=dap".into()]), ..Default::default() };
        app.config.debug.adapters.insert("gdb".into(), over);
        write_run_toml(&app, &DEMO.replace("\"fake\"", "\"gdb\""));
        let _ = running(&mut app, &mut fakes).await;
        assert!(app.debug.session.as_ref().unwrap().trusted_paging, "a program called gdb");
        let _ = std::fs::remove_dir_all(dir);
        // `gdb_running` names the adapter `gdb` and runs `sh`.
        let (app, dir, _fakes, _fake) = gdb_running("trust-wrapper").await;
        assert!(!app.debug.session.as_ref().unwrap().trusted_paging, "a wrapper under the name");
        let _ = std::fs::remove_dir_all(dir);
        let (mut app, dir, mut fakes) = setup("trust-fake", Order::LaunchEarly);
        let _ = running(&mut app, &mut fakes).await;
        assert!(!app.debug.session.as_ref().unwrap().trusted_paging, "an adapter not named gdb");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn t_on_variables_opens_the_menu_and_shows_frames() {
        let (mut app, dir, _fake, _c) = vars_paused("vars-t").await;
        assert_eq!(app.debug_panel.tab(), DebugTab::Variables);
        press(&mut app, KeyCode::Char('t'));
        assert!(app.menu.is_some(), "the thread menu is open");
        assert_eq!(app.debug_panel.tab(), DebugTab::Frames, "the thread row that anchors it is Frames'");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn the_variables_keys_by_context() {
        let (mut app, dir, mut fake, _c) = vars_paused("vars-keys").await;
        let dbg = |d| Some(Action::Debug(d));
        let k = |c| key(c, KeyModifiers::NONE);
        assert_eq!(action_of(&mut app, k(KeyCode::Right)), dbg(DebugAction::Expand));
        assert_eq!(action_of(&mut app, k(KeyCode::Left)), dbg(DebugAction::Collapse));
        assert_eq!(action_of(&mut app, k(KeyCode::Enter)), dbg(DebugAction::Open));
        assert_eq!(action_of(&mut app, k(F7)), dbg(DebugAction::StepInto));
        assert_eq!(action_of(&mut app, k(F8)), dbg(DebugAction::StepOver));
        assert_eq!(action_of(&mut app, k(F9)), dbg(DebugAction::Resume));
        assert_eq!(action_of(&mut app, key(F8, KeyModifiers::SHIFT)), dbg(DebugAction::StepOut));
        assert_eq!(action_of(&mut app, key(KeyCode::F(10), KeyModifiers::ALT)), dbg(DebugAction::ShowExecutionPoint));
        assert_eq!(action_of(&mut app, k(KeyCode::Char('t'))), dbg(DebugAction::ChooseThread));
        assert_eq!(action_of(&mut app, k(KeyCode::Char('s'))), dbg(DebugAction::ChooseSession));
        assert_eq!(
            action_of(&mut app, key(KeyCode::Right, KeyModifiers::ALT)),
            Some(Action::App(crate::actions::AppAction::NextToolWindowTab)),
            "Alt+Right"
        );
        // In the editor Right is the editor's.
        app.focus.set(PanelId::Editor);
        assert!(!matches!(action_of(&mut app, k(KeyCode::Right)), Some(Action::Debug(_))));
        // The key really expands.
        in_vars(&mut app);
        read_vars(&mut app, &mut fake).await;
        var_go_to(&mut app, "Registers");
        assert_eq!(var_rows(&mut app).last().map(String::as_str), Some("▸ Registers"));
        app.handle_key(k(KeyCode::Right));
        assert_eq!(var_rows(&mut app).last().map(String::as_str), Some("▾ Registers …"));
        app.handle_key(k(KeyCode::Left));
        assert_eq!(var_rows(&mut app).last().map(String::as_str), Some("▸ Registers …"));
        // The tab keys walk Frames, Variables, Disassembly, Console.
        app.handle_key(key(KeyCode::Right, KeyModifiers::ALT));
        assert_eq!(app.debug_panel.tab(), DebugTab::Disassembly);
        app.handle_key(key(KeyCode::Right, KeyModifiers::ALT));
        assert_eq!(app.debug_panel.tab(), DebugTab::Console);
        app.handle_key(key(KeyCode::Left, KeyModifiers::ALT));
        assert_eq!(app.debug_panel.tab(), DebugTab::Disassembly);
        app.handle_key(key(KeyCode::Left, KeyModifiers::ALT));
        assert_eq!(app.debug_panel.tab(), DebugTab::Variables);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_stop_keeps_the_variables_tab() {
        let (mut app, dir, mut fakes) = setup("vars-stop-keeps", Order::LaunchEarly);
        let a = six(&mut app);
        let (mut fake, _) = running(&mut app, &mut fakes).await;
        app.debug_panel.set_tab(DebugTab::Variables);
        stop_at(&mut app, &mut fake, 7, &a, 3).await;
        assert_eq!(app.debug_panel.tab(), DebugTab::Variables, "a stop never switches the tab");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- watches and Evaluate (yman 435)

    /// Every `evaluate` this file sends carries the watch context: `repl` runs any debugger command in gdb.
    fn assert_watch_context(req: &Value) {
        assert_eq!(req["command"], "evaluate");
        assert_eq!(req["arguments"]["context"], "watch", "{req}");
    }

    /// The Evaluate dialog's text and check, as shown.
    fn evaluate_dialog(app: &App) -> (String, bool) {
        let d = app.dialog.as_ref().expect("a dialog");
        assert!(matches!(d.id, DialogId::DebugEvaluate), "{:?}", d.id);
        match &d.kind {
            crate::ui::dialog::DialogKind::Input { input, check, .. } => (input.text.clone(), check.as_ref().expect("a check row").on),
            k => panic!("not an input: {k:?}"),
        }
    }

    /// Alt+F8 and the dialog's answer.
    fn evaluate(app: &mut App, text: &str, add: bool) {
        app.perform(Action::Debug(DebugAction::Evaluate));
        answer_dialog(app, crate::ui::dialog::DialogResult::TextChecked(text.into(), add));
    }

    /// Pumps the adapter's messages until the Variables rows are `want`.
    async fn pump_rows(app: &mut App, want: impl Fn(&[String]) -> bool) {
        loop {
            let rows = app.debug_panel.var_rows();
            if want(&rows) {
                return;
            }
            super::super::tests::handle_next(app, |m| matches!(m, AppMsg::Dap(_))).await;
        }
    }

    /// `read_new` for a tree with `watches` watch rows: the tick asks `scopes` and then each watch's `evaluate`
    /// (returned unanswered); the two open scopes are read.
    async fn read_new_watched(app: &mut App, fake: &mut FakeAdapter, watches: usize) -> Vec<Value> {
        app.debug_sync_vars();
        let scopes = fake.recv("scopes").await;
        let mut evaluates = Vec::new();
        for _ in 0..watches {
            let req = fake.recv("evaluate").await;
            assert_watch_context(&req);
            evaluates.push(req);
        }
        fake.respond(&scopes, new_scopes());
        pump_until(app, |a| a.debug_panel.var_count() == 3 + watches).await;
        answer_scopes(fake, new_children).await;
        pump_until(app, |a| a.debug_panel.var_count() == 7 + watches).await;
        evaluates
    }

    fn struct_point(reference: i64) -> Value {
        json!({"result": "", "type": "struct point", "variablesReference": reference, "namedVariables": 2})
    }

    #[tokio::test]
    async fn an_evaluate_is_sent_with_the_watch_context() {
        let (mut app, dir, mut fake, _c) = vars_paused("eval-once").await;
        app.perform(Action::Debug(DebugAction::Evaluate));
        assert!(!evaluate_dialog(&app).1, "the check starts off");
        answer_dialog(&mut app, crate::ui::dialog::DialogResult::TextChecked("sum + 1".into(), false));
        let req = fake.recv("evaluate").await;
        assert_watch_context(&req);
        assert_eq!(req["arguments"], json!({"expression": "sum + 1", "frameId": 0, "context": "watch"}));
        fake.respond(&req, json!({"result": "1", "type": "int", "variablesReference": 0}));
        pump_until(&mut app, |a| texts(a).iter().any(|t| t.starts_with("Evaluate:"))).await;
        assert_eq!(last(&app), (Level::Info, "Evaluate: sum + 1 = 1  int".to_string()));
        assert_eq!(app.debug_panel.texts().last().copied(), Some("Evaluate: sum + 1 = 1  int"));
        assert_eq!(app.debug_panel.severities().last(), Some(&None));
        assert_eq!(app.debug_panel.var_count(), 0, "nothing was added");
        assert!(app.debug_panel.watches().is_empty());
        // No type: no trailing gap.
        evaluate(&mut app, "n", false);
        let req = fake.recv("evaluate").await;
        assert_watch_context(&req);
        fake.respond(&req, json!({"result": "7"}));
        pump_until(&mut app, |a| texts(a).iter().any(|t| t == "Evaluate: n = 7")).await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_failed_evaluate_is_a_warning() {
        let (mut app, dir, mut fake, _c) = vars_paused("eval-failed").await;
        evaluate(&mut app, "nosuch", false);
        let req = fake.recv("evaluate").await;
        assert_watch_context(&req);
        fake.respond_error(&req, "No symbol \"nosuch\" in current context.");
        let text = "Evaluate: nosuch: No symbol \"nosuch\" in current context.";
        pump_until(&mut app, |a| texts(a).iter().any(|t| t == text)).await;
        assert_eq!(last(&app), (Level::Warn, text.to_string()));
        assert_eq!(app.debug_panel.texts().last().copied(), Some(text));
        assert_eq!(app.debug_panel.severities().last(), Some(&Some(Severity::Warning)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn an_evaluate_of_an_older_choice_is_dropped() {
        let (mut app, dir, _fake, _c) = vars_paused("eval-older").await;
        let (toasts, console) = (texts(&app), app.debug_panel.texts().len());
        let old = app.debug_panel.selection_seq() - 1;
        for result in [Ok(json!({"result": "1", "type": "int"})), Err("boom".to_string())] {
            let kind = TagKind::Evaluate { seq: old, expression: "x".into() };
            let epoch = epoch_of(&app);
            inject(&mut app, DapBody::Response { tag: DapTag { epoch, kind }, result });
        }
        assert_eq!(texts(&app), toasts);
        assert_eq!(app.debug_panel.texts().len(), console);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn an_evaluate_while_stopping_is_silent() {
        let (mut app, dir, _fake, _c) = vars_paused("eval-stopping").await;
        let (toasts, console) = (texts(&app), app.debug_panel.texts().len());
        ctrl_f2(&mut app);
        pump_until(&mut app, |a| a.debug.phase() == Some(Phase::Stopping)).await;
        for result in [Ok(json!({"result": "1", "type": "int"})), Err("not available".to_string())] {
            let kind = TagKind::Evaluate { seq: app.debug_panel.selection_seq(), expression: "x".into() };
            let epoch = epoch_of(&app);
            inject(&mut app, DapBody::Response { tag: DapTag { epoch, kind }, result });
        }
        assert_eq!(app.debug_panel.texts().len(), console);
        assert!(texts(&app).iter().all(|t| !t.starts_with("Evaluate")), "{:?} then {:?}", toasts, texts(&app));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn an_expression_with_a_control_character_is_refused() {
        let (mut app, dir, mut fake, _c) = vars_paused("eval-control").await;
        read_vars(&mut app, &mut fake).await;
        for (text, add) in [("a\nb", true), ("a\u{1b}b", false), ("a\u{1b}b", true), ("a\tb", false)] {
            evaluate(&mut app, text, add);
            assert_eq!(last(&app), (Level::Warn, "An expression is one line of plain text".to_string()), "{text:?}");
        }
        assert!(sent_since(&mut fake).await.iter().all(|c| c != "evaluate"));
        assert!(app.debug_panel.watches().is_empty());
        // Blank is nothing, and a line break around the text is trimmed away.
        let toasts = texts(&app).len();
        evaluate(&mut app, "  \n ", true);
        assert_eq!(texts(&app).len(), toasts);
        evaluate(&mut app, "\n x \n", true);
        assert_eq!(app.debug_panel.watches(), ["x"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn evaluate_needs_a_pause() {
        let (mut app, dir, mut fakes) = setup("eval-running", Order::LaunchEarly);
        let _ = six(&mut app);
        let (_fake, _) = running(&mut app, &mut fakes).await;
        app.focus.set(PanelId::Editor);
        assert_ne!(action_of(&mut app, key(F8, KeyModifiers::ALT)), Some(Action::Debug(DebugAction::Evaluate)));
        app.perform(Action::Debug(DebugAction::Evaluate));
        assert_eq!(last(&app), (Level::Info, "No paused debug session".to_string()));
        assert!(app.dialog.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn alt_f8_and_delete_are_bound() {
        let (mut app, dir, mut fake, _c) = vars_paused("eval-keys").await;
        let dbg = |d| Some(Action::Debug(d));
        app.focus.set(PanelId::Editor);
        assert_eq!(action_of(&mut app, key(F8, KeyModifiers::ALT)), dbg(DebugAction::Evaluate));
        in_vars(&mut app);
        assert_eq!(action_of(&mut app, key(F8, KeyModifiers::ALT)), dbg(DebugAction::Evaluate), "and from the Debug window");
        assert_eq!(action_of(&mut app, key(KeyCode::Delete, KeyModifiers::NONE)), dbg(DebugAction::RemoveWatch));
        // Delete reaches the watch.
        read_vars(&mut app, &mut fake).await;
        evaluate(&mut app, "p", true);
        assert_eq!(app.debug_panel.watches(), ["p"]);
        let req = fake.recv("evaluate").await;
        assert_watch_context(&req);
        in_vars(&mut app);
        press(&mut app, KeyCode::Delete);
        assert!(app.debug_panel.watches().is_empty());
        assert_eq!(var_rows(&mut app).len(), 7);
        // On a scope row it does nothing.
        press(&mut app, KeyCode::Delete);
        assert_eq!(var_rows(&mut app).len(), 7);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn the_dialog_remembers_the_check() {
        let (mut app, dir, _fake, _c) = vars_paused("eval-check").await;
        evaluate(&mut app, "x", true);
        app.perform(Action::Debug(DebugAction::Evaluate));
        assert!(evaluate_dialog(&app).1, "reopened with the check on");
        answer_dialog(&mut app, crate::ui::dialog::DialogResult::TextChecked("y".into(), false));
        app.perform(Action::Debug(DebugAction::Evaluate));
        assert!(!evaluate_dialog(&app).1, "and off again");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn the_dialog_is_prefilled_from_the_caret() {
        use crate::editor::selection::Selection;
        let (mut app, dir, _fake, _c) = vars_paused("eval-prefill").await;
        let dialog_text = |app: &mut App, from: usize, to: usize| {
            app.editor.active_buffer_mut().expect("the stop opened a file").view.set_sel(Selection::new(from, to));
            app.perform(Action::Debug(DebugAction::Evaluate));
            let text = evaluate_dialog(app).0;
            app.dialog = None;
            text
        };
        assert_eq!(dialog_text(&mut app, 4, 4), "l1", "the identifier at the caret");
        assert_eq!(dialog_text(&mut app, 3, 4), "l", "a short selection first");
        assert_eq!(dialog_text(&mut app, 0, 4), "l1", "a selection with a line break falls back to the word");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_watch_is_evaluated_at_each_stop() {
        let (mut app, dir, mut fake, c) = vars_paused("watch-stops").await;
        read_vars(&mut app, &mut fake).await;
        evaluate(&mut app, "p", true);
        assert_eq!(app.debug_panel.tab(), DebugTab::Variables);
        let req = fake.recv("evaluate").await;
        assert_watch_context(&req);
        assert_eq!(req["arguments"], json!({"expression": "p", "frameId": 0, "context": "watch"}));
        assert_eq!(var_rows(&mut app)[0], "  p …", "pending until the answer");
        fake.respond(&req, struct_point(9));
        pump_rows(&mut app, |r| r[0] == "▸ p  struct point").await;
        assert_eq!(var_rows(&mut app)[1], "▾ Arguments", "the scopes follow");
        press(&mut app, KeyCode::F(8));
        step_stop(&mut app, &mut fake, &c, 5).await;
        let evaluates = read_new_watched(&mut app, &mut fake, 1).await;
        assert_eq!(evaluates[0]["arguments"], json!({"expression": "p", "frameId": 0, "context": "watch"}), "again, with no key");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn an_opened_watch_reopens_by_its_name() {
        let (mut app, dir, mut fake, c) = vars_paused("watch-reopen").await;
        read_vars(&mut app, &mut fake).await;
        evaluate(&mut app, "p", true);
        let req = fake.recv("evaluate").await;
        assert_watch_context(&req);
        fake.respond(&req, struct_point(9));
        pump_rows(&mut app, |r| r[0] == "▸ p  struct point").await;
        in_vars(&mut app);
        press(&mut app, KeyCode::Right);
        app.debug_sync_vars();
        let req = fake.recv("variables").await;
        assert_eq!(req["arguments"]["variablesReference"], 9);
        fake.respond(&req, json!({"variables": [leaf("x", "1"), leaf("y", "2")]}));
        pump_rows(&mut app, |r| r[0] == "▾ p  struct point" && r.len() > 2 && r[2] == "    y = 2  int").await;
        next_stop(&mut app, &mut fake, &c, 5).await;
        let evaluates = read_new_watched(&mut app, &mut fake, 1).await;
        fake.respond(&evaluates[0], struct_point(20));
        pump_rows(&mut app, |r| r[0].starts_with("▾ p")).await;
        let req = fake.recv("variables").await;
        assert_eq!(req["arguments"]["variablesReference"], 20, "the new number, asked with no key");
        fake.respond(&req, json!({"variables": [leaf("x", "3"), leaf("y", "4")]}));
        pump_rows(&mut app, |r| r.len() > 2 && r[2] == "    y = 4  int").await;
        assert_eq!(var_rows(&mut app)[..2], ["▾ p  struct point", "    x = 3  int"]);
        let sent = sent_since(&mut fake).await;
        assert!(sent.iter().all(|c| c != "variables"), "nothing for 9: {sent:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_failed_watch_raises_no_toast() {
        let (mut app, dir, mut fake, c) = vars_paused("watch-failed").await;
        read_vars(&mut app, &mut fake).await;
        let before = texts(&app);
        evaluate(&mut app, "q", true);
        let req = fake.recv("evaluate").await;
        assert_watch_context(&req);
        fake.respond_error(&req, "No symbol \"q\" in current context.");
        pump_rows(&mut app, |r| r[0].ends_with("could not evaluate: No symbol \"q\" in current context.")).await;
        assert_eq!(var_rows(&mut app)[0], "  q  could not evaluate: No symbol \"q\" in current context.");
        assert_eq!(texts(&app), before, "no toast");
        next_stop(&mut app, &mut fake, &c, 5).await;
        let evaluates = read_new_watched(&mut app, &mut fake, 1).await;
        fake.respond(&evaluates[0], json!({"result": "4", "type": "int", "variablesReference": 0}));
        pump_rows(&mut app, |r| r[0] == "  q = 4  int").await;
        assert_eq!(texts(&app), before);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn watches_wait_for_the_window() {
        let (mut app, dir, mut fake, c) = vars_paused("watch-hidden").await;
        read_vars(&mut app, &mut fake).await;
        evaluate(&mut app, "p", true);
        let req = fake.recv("evaluate").await;
        assert_watch_context(&req);
        fake.respond(&req, struct_point(9));
        pump_rows(&mut app, |r| r[0] == "▸ p  struct point").await;
        app.layout.hide(ToolWindowId::Debug);
        app.focus.set(PanelId::Editor);
        press(&mut app, KeyCode::F(8));
        step_stop(&mut app, &mut fake, &c, 5).await;
        app.debug_sync_vars();
        let sent = sent_since(&mut fake).await;
        assert!(sent.iter().all(|c| c != "evaluate" && c != "scopes"), "hidden: {sent:?}");
        app.layout.show(ToolWindowId::Debug);
        app.debug_sync_vars();
        let scopes = fake.recv("scopes").await;
        let req = fake.recv("evaluate").await;
        assert_watch_context(&req);
        assert_eq!(req["arguments"]["expression"], "p");
        drop(scopes);
        let more = sent_since(&mut fake).await;
        assert!(more.iter().all(|c| c != "evaluate"), "one evaluate per watch: {more:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_watch_of_an_older_choice_is_dropped() {
        let (mut app, dir, mut fake, _c) = vars_paused("watch-older").await;
        read_vars(&mut app, &mut fake).await;
        evaluate(&mut app, "p", true);
        let req = fake.recv("evaluate").await;
        assert_watch_context(&req);
        let old = app.debug_panel.selection_seq();
        // Another frame is chosen; its tree has `p` pending again.
        in_frames(&mut app);
        press(&mut app, KeyCode::Down);
        assert!(app.debug_panel.selection_seq() > old);
        in_vars(&mut app);
        let (rows, toasts) = (var_rows(&mut app), texts(&app));
        assert_eq!(rows, ["  p …"]);
        for result in [Ok(struct_point(9)), Err("boom".to_string())] {
            let kind = TagKind::Watch { node: 0, seq: old };
            let epoch = epoch_of(&app);
            inject(&mut app, DapBody::Response { tag: DapTag { epoch, kind }, result });
            assert_eq!(var_rows(&mut app), rows, "the old answer fills nothing");
        }
        assert_eq!(texts(&app), toasts);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_watch_added_while_running_waits_for_the_stop() {
        let (mut app, dir, mut fakes) = setup("watch-running", Order::LaunchEarly);
        let a = six(&mut app);
        let (mut fake, _) = running(&mut app, &mut fakes).await;
        app.debug_evaluate("w".into(), true);
        assert_eq!(app.debug_panel.watches(), ["w"]);
        app.debug_sync_vars();
        let sent = sent_since(&mut fake).await;
        assert!(sent.iter().all(|c| c != "evaluate" && c != "scopes"), "{sent:?}");
        stop_at(&mut app, &mut fake, 7, &a, 3).await;
        app.debug_sync_vars();
        let _scopes = fake.recv("scopes").await;
        let req = fake.recv("evaluate").await;
        assert_watch_context(&req);
        assert_eq!(req["arguments"]["expression"], "w");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- conditional and log breakpoints (yman 447) ----

    fn cond(t: &str) -> BreakpointSpec {
        BreakpointSpec { condition: Some(t.into()), ..Default::default() }
    }

    fn logging(t: &str) -> BreakpointSpec {
        BreakpointSpec { log_message: Some(t.into()), ..Default::default() }
    }

    fn spec_of(app: &App, path: &Path, line: usize) -> BreakpointSpec {
        state(app, path, line).spec
    }

    /// Everything one `setBreakpoints` carries, as the adapter sees it.
    fn entries(m: &Value) -> Value {
        m["arguments"]["breakpoints"].clone()
    }

    #[tokio::test]
    async fn a_condition_reaches_the_adapter() {
        let (mut app, dir, _fakes, mut fake) = gdb_running("spec-condition").await;
        let a = six(&mut app);
        toggle(&mut app, &a, 3);
        app.on_tick();
        let first = fake.recv("setBreakpoints").await;
        assert_eq!(entries(&first), json!([{"line": 4}]));
        assert!(app.editor.set_breakpoint_spec(&a, 3, cond("i == 3")));
        app.debug_sync_breakpoints();
        let set = fake.recv("setBreakpoints").await;
        assert_eq!(entries(&set), json!([{"line": 4, "condition": "i == 3"}]));
        app.debug_sync_breakpoints();
        app.on_tick();
        assert_quiet(&mut app, &mut fake, "q1.log").await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_log_message_gets_a_line_end_under_gdb() {
        let (mut app, dir, _fakes, mut fake) = gdb_running("spec-log-gdb").await;
        let a = six(&mut app);
        toggle(&mut app, &a, 3);
        assert!(app.editor.set_breakpoint_spec(&a, 3, logging("i={i}")));
        app.on_tick();
        let set = fake.recv("setBreakpoints").await;
        assert_eq!(entries(&set), json!([{"line": 4, "logMessage": "i={i}\n"}]));
        assert_eq!(spec_of(&app, &a, 3), logging("i={i}"), "the mark keeps the text as typed");
        let _ = std::fs::remove_dir_all(&dir);
        // An adapter that is not gdb gets the text as it is.
        let (mut app, dir, mut fakes) = setup("spec-log-other", Order::LaunchEarly);
        let a = six(&mut app);
        toggle(&mut app, &a, 3);
        app.editor.set_breakpoint_spec(&a, 3, logging("i={i}"));
        let (_fake, sets) = running(&mut app, &mut fakes).await;
        assert_eq!(entries(&sets[0]), json!([{"line": 4, "logMessage": "i={i}"}]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wire_breakpoints_adds_the_line_end_only_when_asked() {
        let path = PathBuf::from("/x/a.c");
        let marks: BTreeMap<PathBuf, Vec<(usize, BreakpointSpec)>> = [(
            path.clone(),
            vec![
                (1, BreakpointSpec::default()),
                (3, cond("c")),
                (5, logging("m")),
                (6, BreakpointSpec { condition: Some("c".into()), log_message: Some("m".into()), ..Default::default() }),
            ],
        )]
        .into_iter()
        .collect();
        let at = |log: bool| wire_breakpoints(&marks, log)[&path].clone();
        let sb = |line, condition: Option<&str>, log: Option<&str>| SourceBreakpoint {
            line,
            condition: condition.map(Into::into),
            log_message: log.map(Into::into),
            ..Default::default()
        };
        assert_eq!(at(true), vec![sb(1, None, None), sb(3, Some("c"), None), sb(5, None, Some("m\n")), sb(6, Some("c"), Some("m\n"))]);
        assert_eq!(at(false)[2], sb(5, None, Some("m")));
    }

    fn hits(t: &str) -> BreakpointSpec {
        BreakpointSpec { hit_condition: Some(t.into()), ..Default::default() }
    }

    fn off() -> BreakpointSpec {
        BreakpointSpec { enabled: false, ..Default::default() }
    }

    #[test]
    fn wire_breakpoints_leaves_a_disabled_mark_out() {
        let (a, b) = (PathBuf::from("/x/a.c"), PathBuf::from("/x/b.c"));
        let marks: BTreeMap<PathBuf, Vec<(usize, BreakpointSpec)>> = [
            (
                a.clone(),
                vec![
                    (1, BreakpointSpec::default()),
                    (3, off()),
                    (5, BreakpointSpec { condition: Some("c".into()), enabled: false, ..Default::default() }),
                ],
            ),
            (b.clone(), vec![(2, off())]),
        ]
        .into_iter()
        .collect();
        for gdb in [false, true] {
            let wired = wire_breakpoints(&marks, gdb);
            assert_eq!(wired[&a], vec![SourceBreakpoint::at(1)], "gdb {gdb}: only the enabled mark");
            assert!(!wired.contains_key(&b), "gdb {gdb}: a file with only disabled marks is absent");
        }
        // A disable reaches the adapter as an empty list for the file that left `now`.
        let sent = wire_breakpoints(&[(b.clone(), vec![(2, BreakpointSpec::default())])].into_iter().collect(), false);
        let now = wire_breakpoints(&marks, false);
        let open: BTreeSet<PathBuf> = [a.clone(), b.clone()].into();
        let changes = breakpoint_changes(&sent, &open, &now, &open);
        assert_eq!(changes[&b], Vec::<SourceBreakpoint>::new());
        assert_eq!(changes[&a], vec![SourceBreakpoint::at(1)]);
    }

    #[test]
    fn wire_breakpoints_turns_a_gdb_hit_count_into_hits_to_skip() {
        let path = PathBuf::from("/x/a.c");
        let marks: BTreeMap<PathBuf, Vec<(usize, BreakpointSpec)>> =
            [(path.clone(), vec![(1, hits("3")), (2, hits("1")), (3, hits("0")), (4, hits("i*2")), (5, hits(" 4 ")), (6, hits(">2"))])]
                .into_iter()
                .collect();
        let sent = |gdb: bool| wire_breakpoints(&marks, gdb)[&path].iter().map(|b| b.hit_condition.clone().unwrap()).collect::<Vec<_>>();
        assert_eq!(sent(true), ["2", "0", "0", "i*2", "3", ">2"]);
        assert_eq!(sent(false), ["3", "1", "0", "i*2", " 4 ", ">2"].map(String::from).to_vec(), "other adapters get the text as typed");
    }

    #[tokio::test]
    async fn an_answer_keeps_the_spec() {
        let (mut app, dir, mut fakes) = setup("spec-answer", Order::LaunchEarly);
        let a = six(&mut app);
        toggle(&mut app, &a, 1);
        toggle(&mut app, &a, 2);
        app.editor.set_breakpoint_spec(&a, 1, cond("i == 1"));
        app.editor.set_breakpoint_spec(&a, 2, logging("hi"));
        let _ = running(&mut app, &mut fakes).await;
        answered(&mut app, &a, vec![1, 2], vec![bp(json!({"id": 5, "verified": true, "line": 2})), bp(json!({"id": 6, "verified": true}))]);
        assert_eq!((state(&app, &a, 1).state, state(&app, &a, 1).id), (BpState::Verified, Some(5)));
        assert_eq!((spec_of(&app, &a, 1), spec_of(&app, &a, 2)), (cond("i == 1"), logging("hi")));
        changed(&mut app, "removed", json!({"id": 5, "verified": true}));
        assert_eq!(state(&app, &a, 1).state, BpState::Failed);
        assert_eq!(spec_of(&app, &a, 1), cond("i == 1"), "a removed event keeps the spec");
        app.debug_ended(String::new());
        assert_eq!((state(&app, &a, 1).state, spec_of(&app, &a, 1), spec_of(&app, &a, 2)), (BpState::Idle, cond("i == 1"), logging("hi")));
        app.debug_root_changed();
        assert_eq!((spec_of(&app, &a, 1), spec_of(&app, &a, 2)), (cond("i == 1"), logging("hi")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_spec_change_while_paused_is_sent_at_once() {
        let (mut app, dir, mut fakes) = setup("spec-paused", Order::LaunchEarly);
        let a = six(&mut app);
        toggle(&mut app, &a, 1);
        let mut fake = paused(&mut app, &mut fakes, &a, 4).await;
        // The dialog's answer syncs by itself: no tick in between.
        app.debug_set_breakpoint_text(a.clone(), 1, BreakpointField::Condition, " i > 2 ");
        let set = fake.recv("setBreakpoints").await;
        assert_eq!(entries(&set), json!([{"line": 2, "condition": "i > 2"}]));
        assert_eq!(spec_of(&app, &a, 1), cond("i > 2"));
        // Nothing else is resent.
        app.on_tick();
        assert_quiet(&mut app, &mut fake, "q1.log").await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- disabled breakpoints and hit counts (yman 454); the fake adapter, not gdb, unless said ----

    fn toggle_enabled(app: &mut App, line: usize) {
        at_line(app, line);
        app.perform(Action::Debug(DebugAction::ToggleBreakpointEnabled));
    }

    #[tokio::test]
    async fn toggling_a_breakpoint_while_paused_sends_the_file_at_once() {
        let (mut app, dir, mut fakes) = setup("enable-paused", Order::LaunchEarly);
        let a = six(&mut app);
        toggle(&mut app, &a, 1);
        toggle(&mut app, &a, 3);
        let mut fake = paused(&mut app, &mut fakes, &a, 5).await;
        toggle_enabled(&mut app, 1);
        assert_eq!(entries(&fake.recv("setBreakpoints").await), json!([{"line": 4}]), "the disabled one is left out");
        assert!(!spec_of(&app, &a, 1).enabled && keys(&app, &a) == [1, 3], "the mark stays");
        toggle_enabled(&mut app, 1);
        assert_eq!(entries(&fake.recv("setBreakpoints").await), json!([{"line": 2}, {"line": 4}]));
        assert!(spec_of(&app, &a, 1).enabled);
        app.on_tick();
        assert_quiet(&mut app, &mut fake, "q1.log").await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn disabling_the_only_breakpoint_of_a_file_sends_an_empty_list() {
        let (mut app, dir, mut fakes) = setup("enable-only", Order::LaunchEarly);
        let a = six(&mut app);
        toggle(&mut app, &a, 2);
        let mut fake = paused(&mut app, &mut fakes, &a, 5).await;
        toggle_enabled(&mut app, 2);
        assert_eq!(entries(&fake.recv("setBreakpoints").await), json!([]));
        assert_eq!(keys(&app, &a), [2]);
        toggle_enabled(&mut app, 2);
        assert_eq!(entries(&fake.recv("setBreakpoints").await), json!([{"line": 3}]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_disabled_mark_is_not_in_the_first_snapshot() {
        let (mut app, dir, mut fakes) = setup("enable-start", Order::LaunchEarly);
        let a = six(&mut app);
        toggle(&mut app, &a, 1);
        toggle(&mut app, &a, 3);
        app.editor.set_breakpoint_spec(&a, 1, BreakpointSpec { enabled: false, ..Default::default() });
        let (_fake, sets) = running(&mut app, &mut fakes).await;
        assert_eq!(sets.len(), 1);
        assert_eq!(entries(&sets[0]), json!([{"line": 4}]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_hit_count_reaches_the_adapter_as_typed() {
        // The fake adapter is not gdb: the text is not translated.
        let (mut app, dir, mut fakes) = setup("hit-count-wire", Order::LaunchEarly);
        let a = six(&mut app);
        toggle(&mut app, &a, 1);
        let mut fake = paused(&mut app, &mut fakes, &a, 4).await;
        app.debug_set_breakpoint_text(a.clone(), 1, BreakpointField::HitCount, " 3 ");
        assert_eq!(entries(&fake.recv("setBreakpoints").await), json!([{"line": 2, "hitCondition": "3"}]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn toggling_without_a_breakpoint_says_so() {
        let (mut app, dir) = test_app("enable-nomark");
        six(&mut app);
        at_line(&mut app, 4);
        app.perform(Action::Debug(DebugAction::ToggleBreakpointEnabled));
        assert_eq!(last(&app), (Level::Info, "No breakpoint on line 5: Ctrl+F8 sets one".to_string()));
        app.editor.open_untitled("x");
        app.perform(Action::Debug(DebugAction::ToggleBreakpointEnabled));
        assert_eq!(last(&app), (Level::Info, "A breakpoint needs a file: this tab has none".to_string()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_disabled_mark_forgets_the_adapters_verdict() {
        let (mut app, dir, mut fakes) = setup("enable-forget", Order::LaunchEarly);
        let a = six(&mut app);
        toggle(&mut app, &a, 1);
        let _ = running(&mut app, &mut fakes).await;
        answered(&mut app, &a, vec![1], vec![bp(json!({"id": 5, "verified": true, "line": 3}))]);
        let m = state(&app, &a, 1);
        assert_eq!((m.state, m.id, m.adapter_line), (BpState::Verified, Some(5), Some(2)));
        toggle_enabled(&mut app, 1);
        let m = state(&app, &a, 1);
        assert_eq!((m.state, m.id, m.adapter_line, m.message), (BpState::Idle, None, None, None));
        assert!(!m.spec.enabled, "the spec is kept");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_row_says_what_is_set_and_that_it_is_disabled() {
        let entry = |spec: BreakpointSpec, open: bool, state: BpState| BreakpointEntry {
            path: PathBuf::from("/x/a.c"),
            line: 3,
            mark: BreakpointMark { state, spec, ..Default::default() },
            open,
        };
        let all = BreakpointSpec {
            condition: Some("i == 3".into()),
            log_message: Some("i={i}\u{1b}[0m".into()),
            hit_condition: Some("3".into()),
            enabled: true,
        };
        assert_eq!(breakpoint_detail(&all), "if i == 3 · hit count 3 · log i={i}");
        assert_eq!(breakpoint_detail(&BreakpointSpec { hit_condition: Some("2".into()), ..Default::default() }), "hit count 2");
        assert_eq!(breakpoint_detail(&BreakpointSpec::default()), "");
        let off = BreakpointSpec { enabled: false, ..all };
        for state in [BpState::Idle, BpState::Pending, BpState::Verified, BpState::Failed] {
            for open in [true, false] {
                assert_eq!(breakpoint_verdict(&entry(off.clone(), open, state)), "disabled", "{state:?} open {open}");
            }
        }
        assert_eq!(breakpoint_verdict(&entry(BreakpointSpec::default(), false, BpState::Idle)), "file closed");
        assert_eq!(breakpoint_verdict(&entry(BreakpointSpec::default(), true, BpState::Verified)), "verified");
    }

    #[tokio::test]
    async fn a_refused_condition_reads_as_failed() {
        let (mut app, dir, mut fakes) = setup("spec-refused", Order::LaunchEarly);
        let a = six(&mut app);
        toggle(&mut app, &a, 1);
        app.editor.set_breakpoint_spec(&a, 1, cond("nosuch > 1"));
        let _ = running(&mut app, &mut fakes).await;
        let msg = "No symbol \"nosuch\" in current context.";
        answered(&mut app, &a, vec![1], vec![bp(json!({"verified": false, "reason": "failed", "message": msg}))]);
        assert_eq!(state(&app, &a, 1).state, BpState::Failed);
        assert_eq!(spec_of(&app, &a, 1), cond("nosuch > 1"));
        assert_eq!(console(&app).last().map(String::as_str), Some(format!("Breakpoint a.log:2 failed: {msg}").as_str()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn alt_shift_f8() -> KeyEvent {
        KeyEvent::new(KeyCode::F(8), KeyModifiers::ALT | KeyModifiers::SHIFT)
    }

    #[tokio::test]
    async fn alt_shift_f8_is_bound_in_the_editor() {
        let (mut app, dir) = test_app("spec-key");
        load(&mut app, "a.log", "one\ntwo\n");
        app.focus.set(PanelId::Editor);
        assert_eq!(action_of(&mut app, alt_shift_f8()), Some(Action::Debug(DebugAction::EditBreakpoint)));
        let action = Action::Debug(DebugAction::EditBreakpoint);
        assert_eq!(app.keymap.shortcut_for(&action, action.contexts()).as_deref(), Some("Alt+Shift+F8"));
        app.focus.set(PanelId::Project);
        assert_eq!(action_of(&mut app, alt_shift_f8()), None, "an editor key");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The open dialog's id, title, message and the items of a choice or the text and button of an input.
    fn open_dialog(app: &App) -> (DialogId, String, String, Vec<String>) {
        let d = app.dialog.as_ref().expect("a dialog");
        let rows = match &d.kind {
            crate::ui::dialog::DialogKind::Choice { items, .. } => items.clone(),
            crate::ui::dialog::DialogKind::Input { input, ok, .. } => vec![input.text.clone(), ok.clone()],
            k => panic!("neither: {k:?}"),
        };
        (d.id.clone(), d.title.clone(), d.message.clone(), rows)
    }

    fn at_line(app: &mut App, line: usize) {
        app.editor.active_buffer_mut().unwrap().goto_line(line, 0);
    }

    fn edit_breakpoint(app: &mut App) {
        app.perform(Action::Debug(DebugAction::EditBreakpoint));
    }

    #[tokio::test]
    async fn edit_breakpoint_sets_a_condition() {
        use crate::ui::dialog::DialogResult;
        let (mut app, dir) = test_app("spec-edit-condition");
        let a = six(&mut app);
        toggle(&mut app, &a, 1);
        at_line(&mut app, 1);
        edit_breakpoint(&mut app);
        let (id, title, message, items) = open_dialog(&app);
        assert_eq!((title.as_str(), message.as_str()), ("Edit Breakpoint", "a.log:2"));
        assert_eq!(id, DialogId::DebugBreakpoint { path: a.clone(), line: 1 });
        assert_eq!(items, ["Condition: none", "Log message: none (it stops)", "Hit count: none (every hit)"]);
        answer_dialog(&mut app, DialogResult::Choice(0));
        let (id, title, message, rows) = open_dialog(&app);
        assert_eq!(id, DialogId::DebugBreakpointText { path: a.clone(), line: 1, field: BreakpointField::Condition });
        assert_eq!(title, "Breakpoint Condition");
        assert_eq!(message, "Stop at a.log:2 only when this is true (empty: always):");
        assert_eq!(rows, ["", "Set"]);
        answer_dialog(&mut app, DialogResult::Text("  i == 3 ".into()));
        assert_eq!(spec_of(&app, &a, 1), cond("i == 3"));
        edit_breakpoint(&mut app);
        assert_eq!(open_dialog(&app).3, ["Condition: i == 3", "Log message: none (it stops)", "Hit count: none (every hit)"]);
        answer_dialog(&mut app, DialogResult::Choice(0));
        assert_eq!(open_dialog(&app).3[0], "i == 3", "prefilled");
        answer_dialog(&mut app, DialogResult::Text("".into()));
        assert_eq!(spec_of(&app, &a, 1), BreakpointSpec::default());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn edit_breakpoint_sets_a_log_message() {
        use crate::ui::dialog::DialogResult;
        let (mut app, dir) = test_app("spec-edit-log");
        let a = six(&mut app);
        toggle(&mut app, &a, 2);
        at_line(&mut app, 2);
        edit_breakpoint(&mut app);
        answer_dialog(&mut app, DialogResult::Choice(1));
        let (id, title, message, rows) = open_dialog(&app);
        assert_eq!(id, DialogId::DebugBreakpointText { path: a.clone(), line: 2, field: BreakpointField::LogMessage });
        assert_eq!(title, "Log Message");
        assert_eq!(message, "Print this at a.log:3 instead of stopping; {expr} shows a value (empty: stop):");
        assert_eq!(rows, ["", "Set"]);
        answer_dialog(&mut app, DialogResult::Text(" i={i} ".into()));
        assert_eq!(spec_of(&app, &a, 2), logging("i={i}"));
        edit_breakpoint(&mut app);
        assert_eq!(open_dialog(&app).3, ["Condition: none", "Log message: i={i}", "Hit count: none (every hit)"]);
        answer_dialog(&mut app, DialogResult::Choice(1));
        assert_eq!(open_dialog(&app).3[0], "i={i}");
        answer_dialog(&mut app, DialogResult::Text("  ".into()));
        assert_eq!(spec_of(&app, &a, 2), BreakpointSpec::default());
        // A condition kept beside a log message shows in the first item.
        app.editor.set_breakpoint_spec(
            &a,
            2,
            BreakpointSpec { condition: Some("c".into()), log_message: Some("m".into()), ..Default::default() },
        );
        edit_breakpoint(&mut app);
        assert_eq!(open_dialog(&app).3, ["Condition: c", "Log message: m", "Hit count: none (every hit)"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn edit_breakpoint_sets_a_hit_count() {
        use crate::ui::dialog::DialogResult;
        let (mut app, dir) = test_app("spec-edit-hits");
        let a = six(&mut app);
        toggle(&mut app, &a, 1);
        at_line(&mut app, 1);
        edit_breakpoint(&mut app);
        answer_dialog(&mut app, DialogResult::Choice(2));
        let (id, title, message, rows) = open_dialog(&app);
        assert_eq!(id, DialogId::DebugBreakpointText { path: a.clone(), line: 1, field: BreakpointField::HitCount });
        assert_eq!(title, "Hit Count");
        assert_eq!(message, "Stop at a.log:2 from this hit on; a number (empty: every hit):");
        assert_eq!(rows, ["", "Set"]);
        answer_dialog(&mut app, DialogResult::Text(" 3 ".into()));
        assert_eq!(spec_of(&app, &a, 1).hit_condition.as_deref(), Some("3"));
        edit_breakpoint(&mut app);
        assert_eq!(open_dialog(&app).3, ["Condition: none", "Log message: none (it stops)", "Hit count: 3"]);
        answer_dialog(&mut app, DialogResult::Choice(2));
        assert_eq!(open_dialog(&app).3[0], "3", "prefilled");
        answer_dialog(&mut app, DialogResult::Text("  ".into()));
        assert_eq!(spec_of(&app, &a, 1), BreakpointSpec::default(), "blank clears it");
        // A control character is refused and changes nothing.
        app.editor.set_breakpoint_spec(&a, 1, BreakpointSpec { hit_condition: Some("2".into()), ..Default::default() });
        edit_breakpoint(&mut app);
        answer_dialog(&mut app, DialogResult::Choice(2));
        answer_dialog(&mut app, DialogResult::Text("3\u{1b}".into()));
        assert_eq!(last(&app), (Level::Warn, "A hit count is one line of plain text".to_string()));
        assert_eq!(spec_of(&app, &a, 1).hit_condition.as_deref(), Some("2"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn edit_breakpoint_needs_a_mark() {
        let (mut app, dir) = test_app("spec-edit-nomark");
        six(&mut app);
        at_line(&mut app, 4);
        edit_breakpoint(&mut app);
        assert_eq!(last(&app), (Level::Info, "No breakpoint on line 5: Ctrl+F8 sets one".to_string()));
        assert!(app.dialog.is_none());
        // A tab without a file gives the refusal's own hint.
        app.editor.open_untitled("x");
        edit_breakpoint(&mut app);
        assert_eq!(last(&app), (Level::Info, "A breakpoint needs a file: this tab has none".to_string()));
        assert!(app.dialog.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_control_character_is_refused() {
        let (mut app, dir, mut fakes) = setup("spec-control", Order::LaunchEarly);
        let a = six(&mut app);
        toggle(&mut app, &a, 1);
        let (mut fake, _) = running(&mut app, &mut fakes).await;
        let fields = [
            (BreakpointField::Condition, "A condition is one line of plain text"),
            (BreakpointField::LogMessage, "A log message is one line of plain text"),
            (BreakpointField::HitCount, "A hit count is one line of plain text"),
        ];
        for (field, warn) in fields {
            for text in ["a\nb", "a\u{1b}b"] {
                app.debug_set_breakpoint_text(a.clone(), 1, field, text);
                assert_eq!(last(&app), (Level::Warn, warn.to_string()), "{text:?}");
                assert_eq!(spec_of(&app, &a, 1), BreakpointSpec::default());
            }
        }
        app.on_tick();
        assert_quiet(&mut app, &mut fake, "q1.log").await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_mark_gone_under_the_dialog() {
        use crate::ui::dialog::DialogResult;
        let (mut app, dir) = test_app("spec-gone");
        let a = six(&mut app);
        toggle(&mut app, &a, 1);
        at_line(&mut app, 1);
        edit_breakpoint(&mut app);
        answer_dialog(&mut app, DialogResult::Choice(0));
        app.focus.set(PanelId::Editor);
        let d = app.dialog.take().unwrap();
        toggle(&mut app, &a, 1);
        app.finish_dialog(d.id, DialogResult::Text("i".into()));
        assert_eq!(last(&app), (Level::Info, "The breakpoint on a.log:2 is gone".to_string()));
        assert!(keys(&app, &a).is_empty());
        // The same for the first dialog.
        toggle(&mut app, &a, 1);
        edit_breakpoint(&mut app);
        let d = app.dialog.take().unwrap();
        toggle(&mut app, &a, 1);
        app.finish_dialog(d.id, DialogResult::Choice(1));
        assert_eq!(last(&app), (Level::Info, "The breakpoint on a.log:2 is gone".to_string()));
        assert!(app.dialog.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_root_switch_closes_the_breakpoint_dialogs() {
        use crate::ui::dialog::DialogResult;
        let (mut app, dir) = test_app("spec-root");
        let a = six(&mut app);
        toggle(&mut app, &a, 1);
        at_line(&mut app, 1);
        edit_breakpoint(&mut app);
        assert!(app.dialog.is_some());
        app.debug_root_changed();
        assert!(app.dialog.is_none(), "the choice");
        edit_breakpoint(&mut app);
        answer_dialog(&mut app, DialogResult::Choice(0));
        assert!(matches!(open_dialog(&app).0, DialogId::DebugBreakpointText { .. }));
        app.debug_root_changed();
        assert!(app.dialog.is_none(), "the input");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- Run to Cursor (yman 448) ----

    fn live_of(app: &App) -> &Live {
        app.debug.session.as_ref().expect("a session")
    }

    fn run_to_cursor(app: &mut App) {
        app.perform(Action::Debug(DebugAction::RunToCursor));
    }

    fn sb(line: usize, condition: Option<&str>, log: Option<&str>) -> SourceBreakpoint {
        SourceBreakpoint { line, condition: condition.map(Into::into), log_message: log.map(Into::into), ..Default::default() }
    }

    /// The Console without the lines about Run to Cursor's own breakpoint.
    fn breakpoint_lines(app: &App) -> Vec<String> {
        console(app).into_iter().filter(|t| t.contains("Breakpoint") || t.contains("No compiled") || t.contains("No source")).collect()
    }

    /// The adapter reports a stop on thread 7 while a carrier is in place, and jetl's restore is returned; the stack is not answered.
    async fn stop_by_hand(app: &mut App, fake: &mut FakeAdapter) -> Value {
        fake.event("stopped", json!({"reason": "breakpoint", "threadId": 7}));
        pump_until(app, |a| live_of(a).run_to.is_none()).await;
        fake.recv("setBreakpoints").await
    }

    /// Like `settle`, for a second use in one session: the marker line is named, as `settle`'s is already in the Console.
    async fn settle_as(app: &mut App, fake: &FakeAdapter, marker: &str) {
        fake.event("output", json!({"category": "console", "output": format!("{marker}\n")}));
        console_until(app, |a| console(a).iter().any(|t| t == marker)).await;
    }

    /// The answer of the carrier's source is handled and it was placed.
    async fn placed(app: &mut App) {
        pump_until(app, |x| live_of(x).run_to.as_ref().is_some_and(|r| r.answered)).await;
    }

    /// The `continue` of a resume, answered and handled: the session is `Running`.
    async fn continued(app: &mut App, fake: &mut FakeAdapter) -> Value {
        let req = fake.recv("continue").await;
        fake.respond(&req, json!({}));
        pump_until(app, |x| x.debug.phase() == Some(Phase::Running)).await;
        req
    }

    #[test]
    fn with_run_to_keeps_order_and_one_entry_per_line() {
        let list = || vec![sb(1, Some("c"), None), sb(5, None, None)];
        assert_eq!(with_run_to(list(), 3), vec![sb(1, Some("c"), None), sb(3, None, None), sb(5, None, None)]);
        assert_eq!(with_run_to(list(), 5), vec![sb(1, Some("c"), None), sb(5, None, None)]);
        assert_eq!(with_run_to(Vec::new(), 0), vec![sb(0, None, None)]);
        assert_eq!(with_run_to(vec![sb(2, None, Some("m\n"))], 2), vec![sb(2, None, None)], "a log entry is replaced by a plain one");
        assert_eq!(with_run_to(vec![sb(2, Some("c"), None)], 2), vec![sb(2, None, None)], "so is a conditional one");
        assert_eq!(with_run_to(list(), 9), vec![sb(1, Some("c"), None), sb(5, None, None), sb(9, None, None)]);
    }

    #[test]
    fn run_to_gdb_line_takes_only_its_own_lines() {
        let q = RunToQuiet { id: 2, source: PathBuf::from("/tmp/jetl-dap-demo/loop.c"), line: 6 };
        let x = "\u{274c}\u{fe0f} ";
        for t in [
            "Breakpoint 2 at 0x555555555161: file loop.c, line 7.\n".to_string(),
            format!("{x}No compiled code for line 7 in file \"/tmp/jetl-dap-demo/loop.c\".\n"),
            "No compiled code for line 7 in file \"/tmp/jetl-dap-demo/loop.c\".\n".to_string(),
            "Breakpoint 2 (-source /tmp/jetl-dap-demo/loop.c -line 7) pending.\n".to_string(),
            format!("{x}No source file named /tmp/jetl-dap-demo/loop.c.\n"),
            "No source file named /tmp/jetl-dap-demo/loop.c.\n".to_string(),
        ] {
            assert!(run_to_gdb_line(&t, &q), "{t:?}");
        }
        for t in [
            "Breakpoint 12 at 0x555555555161: file loop.c, line 7.\n",
            "Breakpoint 2 at 0x: file loop.c, line 7.\n",
            "Breakpoint 2 at 0x555555555161: file loop.c, line 7.",
            "Breakpoint 2 at 0x555555555161: file loop.c, line x.\n",
            "Breakpoint 2 at 0x555555555161: file loop.c, line .\n",
            "No compiled code for line 8 in file \"/tmp/jetl-dap-demo/loop.c\".\n",
            "No compiled code for line 7 in file \"/tmp/jetl-dap-demo/other.c\".\n",
            "No source file named /tmp/jetl-dap-demo/other.c.\n",
            "Breakpoint 2 (-source /tmp/jetl-dap-demo/loop.c -line 8) pending.\n",
            "Breakpoint 3 (-source /tmp/jetl-dap-demo/loop.c -line 7) pending.\n",
            "sum=10\n",
        ] {
            assert!(!run_to_gdb_line(t, &q), "{t:?}");
        }
    }

    #[tokio::test]
    async fn run_to_cursor_adds_a_plain_entry_and_resumes_on_the_answer() {
        let (mut app, dir, mut fakes) = setup("rtc-plain", Order::LaunchEarly);
        let a = six(&mut app);
        toggle(&mut app, &a, 1);
        app.editor.set_breakpoint_spec(&a, 1, cond("i == 1"));
        let mut fake = paused(&mut app, &mut fakes, &a, 4).await;
        let sent = live_of(&app).sent.clone();
        at_line(&mut app, 4);
        run_to_cursor(&mut app);
        let set = fake.recv("setBreakpoints").await;
        assert_eq!(entries(&set), json!([{"line": 2, "condition": "i == 1"}, {"line": 5}]));
        assert_eq!(live_of(&app).sent, sent, "the temporary entry is not a mark's");
        assert_eq!(keys(&app, &a), [1], "no mark on the caret's line");
        let toasts = app.notifications.len();
        answer(&fake, &set, json!([{"id": 1, "verified": true, "line": 2}, {"id": 9, "verified": true, "line": 5}]));
        placed(&mut app).await;
        let cont = continued(&mut app, &mut fake).await;
        assert_eq!(cont["arguments"]["threadId"], 7);
        assert_eq!(app.notifications.len(), toasts, "placed on its own line: no toast");
        assert_eq!((state(&app, &a, 1).state, state(&app, &a, 1).id), (BpState::Verified, Some(1)));
        assert_eq!(keys(&app, &a), [1]);
        assert!(live_of(&app).run_to_quiet.is_some(), "id 9 is no mark's");
        // The next stop, whatever its reason, takes the temporary entry away.
        let restore = stop_by_hand(&mut app, &mut fake).await;
        assert_eq!(entries(&restore), json!([{"line": 2, "condition": "i == 1"}]));
        assert!(live_of(&app).run_to.is_none() && live_of(&app).run_to_quiet.is_none());
        settle(&mut app, &fake).await;
        assert_eq!(breakpoint_lines(&app), Vec::<String>::new());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn run_to_cursor_on_a_marked_line_sends_it_plain_and_keeps_the_mark() {
        let (mut app, dir, mut fakes) = setup("rtc-marked", Order::LaunchEarly);
        let a = six(&mut app);
        toggle(&mut app, &a, 1);
        toggle(&mut app, &a, 4);
        app.editor.set_breakpoint_spec(&a, 4, cond("i == 3"));
        let mut fake = paused(&mut app, &mut fakes, &a, 4).await;
        answered(
            &mut app,
            &a,
            vec![1, 4],
            vec![bp(json!({"id": 1, "verified": true, "line": 2})), bp(json!({"id": 5, "verified": true, "line": 5}))],
        );
        let recorded = state(&app, &a, 4);
        assert_eq!((recorded.state, recorded.id, recorded.spec.clone()), (BpState::Verified, Some(5), cond("i == 3")));
        settle(&mut app, &fake).await;
        let lines = console(&app);
        at_line(&mut app, 4);
        run_to_cursor(&mut app);
        let set = fake.recv("setBreakpoints").await;
        assert_eq!(entries(&set), json!([{"line": 2}, {"line": 5}]), "one entry on 5, plain");
        answer(
            &fake,
            &set,
            json!([{"id": 1, "verified": true, "line": 2}, {"id": 5, "verified": false, "reason": "failed", "message": "x"}]),
        );
        pump_until(&mut app, |x| live_of(x).run_to.is_none()).await;
        let restore = fake.recv("setBreakpoints").await;
        assert_eq!(entries(&restore), json!([{"line": 2}, {"line": 5, "condition": "i == 3"}]));
        assert_eq!(last(&app), (Level::Warn, "Run to Cursor: a.log:5 failed: x".to_string()));
        assert_eq!(state(&app, &a, 4), recorded, "the mark is what it was");
        assert!(live_of(&app).run_to.is_none());
        assert!(app.debug.suspended());
        settle_as(&mut app, &fake, "settled again").await;
        assert_eq!(console(&app)[..lines.len()], lines[..], "no Console line for it");
        assert_eq!(console(&app).len(), lines.len() + 1, "only the settle line");
        // A second run on the same line, placed.
        run_to_cursor(&mut app);
        let set = fake.recv("setBreakpoints").await;
        assert_eq!(entries(&set), json!([{"line": 2}, {"line": 5}]));
        answer(&fake, &set, json!([{"id": 1, "verified": true, "line": 2}, {"id": 5, "verified": true, "line": 5}]));
        placed(&mut app).await;
        let cont = continued(&mut app, &mut fake).await;
        assert_eq!(cont["arguments"]["threadId"], 7);
        assert_eq!(state(&app, &a, 4), recorded, "the mark is still what it was");
        assert!(live_of(&app).run_to_quiet.is_none(), "id 5 is the mark's");
        assert_eq!(spec_of(&app, &a, 4), cond("i == 3"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_refused_line_is_told_and_nothing_runs() {
        let (mut app, dir, mut fakes) = setup("rtc-refused", Order::LaunchEarly);
        let a = six(&mut app);
        let mut fake = paused(&mut app, &mut fakes, &a, 4).await;
        at_line(&mut app, 0);
        run_to_cursor(&mut app);
        let set = fake.recv("setBreakpoints").await;
        assert_eq!(entries(&set), json!([{"line": 1}]));
        answer(&fake, &set, json!([{"id": 3, "verified": false, "reason": "pending"}]));
        pump_until(&mut app, |x| live_of(x).run_to.is_none()).await;
        let restore = fake.recv("setBreakpoints").await;
        assert_eq!(entries(&restore), json!([]), "the temporary entry is gone at once");
        assert_eq!(last(&app), (Level::Warn, "Run to Cursor: a.log:1 not placed: no code loaded for this line".to_string()));
        assert_eq!(app.debug.phase(), Some(Phase::Suspended));
        assert!(live_of(&app).run_to.is_none());
        assert_quiet(&mut app, &mut fake, "q1.log").await;
        // gdb's own lines come just after the answer.
        let path = a.to_string_lossy();
        output(&fake, "stdout", &format!("\u{274c}\u{fe0f} No compiled code for line 1 in file \"{path}\".\n"));
        output(&fake, "stdout", &format!("Breakpoint 3 (-source {path} -line 1) pending.\n"));
        output(&fake, "stdout", &format!("Breakpoint 4 (-source {path} -line 1) pending.\n"));
        settle(&mut app, &fake).await;
        assert_eq!(breakpoint_lines(&app), [format!("Breakpoint 4 (-source {path} -line 1) pending.")], "another id is the Console's");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_moved_line_is_told_and_runs() {
        let (mut app, dir, mut fakes) = setup("rtc-moved", Order::LaunchEarly);
        let a = six(&mut app);
        let mut fake = paused(&mut app, &mut fakes, &a, 4).await;
        at_line(&mut app, 3);
        run_to_cursor(&mut app);
        let set = fake.recv("setBreakpoints").await;
        assert_eq!(entries(&set), json!([{"line": 4}]));
        answer(&fake, &set, json!([{"id": 9, "verified": true, "line": 6}]));
        placed(&mut app).await;
        continued(&mut app, &mut fake).await;
        assert_eq!(texts(&app).last().map(String::as_str), Some("Run to Cursor: no code on a.log:4, running to line 6"));
        assert_eq!(last(&app).0, Level::Info);
        output(&fake, "stdout", "Breakpoint 9 at 0x1a2b: file a.log, line 6.\n");
        settle(&mut app, &fake).await;
        assert_eq!(breakpoint_lines(&app), Vec::<String>::new(), "the window is open");
        stop_at(&mut app, &mut fake, 7, &a, 6).await;
        output(&fake, "stdout", "Breakpoint 9 at 0x1a2b: file a.log, line 6.\n");
        settle_as(&mut app, &fake, "settled twice").await;
        assert_eq!(breakpoint_lines(&app), ["Breakpoint 9 at 0x1a2b: file a.log, line 6."], "the window closed at the stop");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn an_answer_after_the_user_resumed_does_not_resume_again() {
        let (mut app, dir, mut fakes) = setup("rtc-resumed", Order::LaunchEarly);
        let a = six(&mut app);
        let mut fake = paused(&mut app, &mut fakes, &a, 4).await;
        at_line(&mut app, 4);
        run_to_cursor(&mut app);
        let set = fake.recv("setBreakpoints").await;
        press(&mut app, F9);
        continued(&mut app, &mut fake).await;
        answer(&fake, &set, json!([{"id": 9, "verified": true, "line": 5}]));
        settle(&mut app, &fake).await;
        assert_quiet(&mut app, &mut fake, "q1.log").await;
        let restore = stop_by_hand(&mut app, &mut fake).await;
        assert_eq!(entries(&restore), json!([]));
        // Asked in one pause, answered in the same phase but another epoch: nothing resumes.
        let stack = fake.recv("stackTrace").await;
        fake.respond(&stack, json!({"stackFrames": [frame(&a, 5)]}));
        let threads = fake.recv("threads").await;
        fake.respond(&threads, json!({"threads": [{"id": 7, "name": "t"}]}));
        pump_until(&mut app, |x| point(x).is_some()).await;
        run_to_cursor(&mut app);
        let set = fake.recv("setBreakpoints").await;
        app.debug.session.as_mut().unwrap().run_to.as_mut().unwrap().epoch -= 1;
        answer(&fake, &set, json!([{"id": 10, "verified": true, "line": 5}]));
        placed(&mut app).await;
        assert_quiet(&mut app, &mut fake, "q2.log").await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_mark_change_during_the_run_keeps_the_temporary_entry() {
        let (mut app, dir, mut fakes) = setup("rtc-change", Order::LaunchEarly);
        let a = six(&mut app);
        let mut fake = paused(&mut app, &mut fakes, &a, 4).await;
        at_line(&mut app, 4);
        run_to_cursor(&mut app);
        let set = fake.recv("setBreakpoints").await;
        answer(&fake, &set, json!([{"id": 9, "verified": true, "line": 5}]));
        placed(&mut app).await;
        continued(&mut app, &mut fake).await;
        toggle(&mut app, &a, 0);
        app.on_tick();
        let set = fake.recv("setBreakpoints").await;
        assert_eq!(entries(&set), json!([{"line": 1}, {"line": 5}]));
        assert_eq!(live_of(&app).sent[&a], vec![SourceBreakpoint::at(0)], "sent is the marks alone");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_second_run_in_another_file_restores_the_first() {
        let (mut app, dir, mut fakes) = setup("rtc-two-files", Order::LaunchEarly);
        let a = six(&mut app);
        let mut fake = paused(&mut app, &mut fakes, &a, 4).await;
        at_line(&mut app, 4);
        run_to_cursor(&mut app);
        let first = fake.recv("setBreakpoints").await;
        assert_eq!(source(&first), a.to_string_lossy());
        let b = load(&mut app, "b.log", "x0\nx1\n");
        at_line(&mut app, 0);
        run_to_cursor(&mut app);
        let restore = fake.recv("setBreakpoints").await;
        assert_eq!((source(&restore), entries(&restore)), (a.to_string_lossy().into_owned(), json!([])));
        let second = fake.recv("setBreakpoints").await;
        assert_eq!((source(&second), entries(&second)), (b.to_string_lossy().into_owned(), json!([{"line": 1}])));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn run_to_cursor_ends_with_the_session() {
        let (mut app, dir, mut fakes) = setup("rtc-ends", Order::LaunchEarly);
        let a = six(&mut app);
        let mut fake = paused(&mut app, &mut fakes, &a, 4).await;
        at_line(&mut app, 4);
        run_to_cursor(&mut app);
        fake.recv("setBreakpoints").await;
        assert!(live_of(&app).run_to.is_some());
        app.debug_ended(String::new());
        assert!(app.debug.session.is_none());
        let _fake = paused(&mut app, &mut fakes, &a, 4).await;
        assert!(live_of(&app).run_to.is_none() && live_of(&app).run_to_quiet.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn alt_f9_runs_to_the_cursor_only_while_paused() {
        let (mut app, dir, mut fakes) = setup("rtc-key", Order::LaunchEarly);
        let a = six(&mut app);
        let alt_f9 = key(F9, KeyModifiers::ALT);
        let action = Action::Debug(DebugAction::RunToCursor);
        app.focus.set(PanelId::Editor);
        assert_ne!(action_of(&mut app, alt_f9), Some(action.clone()), "unbound outside a pause");
        run_to_cursor(&mut app);
        assert_eq!(last(&app), (Level::Info, "No paused debug session".to_string()));
        let mut fake = paused(&mut app, &mut fakes, &a, 4).await;
        app.focus.set(PanelId::Editor);
        assert_eq!(action_of(&mut app, alt_f9), Some(action.clone()));
        app.focus.set(PanelId::Debug);
        assert_eq!(action_of(&mut app, alt_f9), Some(action.clone()));
        assert_eq!(app.keymap.shortcut_for(&action, action.contexts()).as_deref(), Some("Alt+F9"));
        // A tab with no file gives the refusal's hint and sends nothing.
        app.editor.open_untitled("x");
        run_to_cursor(&mut app);
        assert_eq!(last(&app), (Level::Info, "A breakpoint needs a file: this tab has none".to_string()));
        assert!(live_of(&app).run_to.is_none());
        assert_quiet(&mut app, &mut fake, "q1.log").await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn no_request_uses_the_repl_context() {
        // gdb's `repl` context runs any debugger command: the word may stand nowhere else in this file.
        let needle = format!("\"{}\"", "repl");
        let source = include_str!("debug.rs");
        assert_eq!(source.matches(needle.as_str()).count(), 1, "only the format! above");
    }

    // ---- View Breakpoints (yman 449) ----

    fn ctrl_shift_f8() -> KeyEvent {
        KeyEvent::new(KeyCode::F(8), KeyModifiers::CONTROL | KeyModifiers::SHIFT)
    }

    /// A closed file `name` with one breakpoint on `line`, its text three lines.
    fn closed_with(app: &mut App, name: &str, line: usize, spec: BreakpointSpec) -> PathBuf {
        let z = load(app, name, "z0\nz1\nz2\n");
        toggle(app, &z, line);
        app.editor.set_breakpoint_spec(&z, line, spec);
        app.editor.force_close(app.editor.index_of(&z).unwrap());
        z
    }

    /// The rows View Breakpoints would show: place, detail, verdict.
    fn rows(app: &App) -> Vec<(String, String, String)> {
        app.breakpoint_items().into_iter().map(|i| (i.place, i.detail, i.verdict)).collect()
    }

    /// The rows of the open palette.
    fn open_rows(app: &App) -> Vec<(String, String, String)> {
        let p = app.palette.as_ref().expect("the palette");
        p.breakpoint_items().iter().map(|i| (i.place.clone(), i.detail.clone(), i.verdict.clone())).collect()
    }

    fn row(place: &str, detail: &str, verdict: &str) -> (String, String, String) {
        (place.to_string(), detail.to_string(), verdict.to_string())
    }

    fn shift_delete() -> KeyEvent {
        KeyEvent::new(KeyCode::Delete, KeyModifiers::SHIFT)
    }

    #[tokio::test]
    async fn ctrl_shift_f8_opens_view_breakpoints() {
        use crate::actions::{AppAction, PaletteKind};
        let (mut app, dir) = test_app("vb-key");
        load(&mut app, "a.log", "one\ntwo\n");
        app.focus.set(PanelId::Editor);
        let want = Action::App(AppAction::OpenPalette(PaletteKind::Breakpoints));
        assert_eq!(action_of(&mut app, ctrl_shift_f8()), Some(want.clone()));
        assert_eq!(app.keymap.shortcut_for(&want, want.contexts()).as_deref(), Some("Ctrl+Shift+F8"));
        app.focus.set(PanelId::Project);
        assert_eq!(action_of(&mut app, ctrl_shift_f8()), Some(want.clone()), "from anywhere");
        assert!(app.palette_actions().iter().any(|a| a.id == "debug.view_breakpoints" && a.action == want));
        app.open_palette(PaletteKind::Actions);
        app.handle_key(ctrl_shift_f8());
        assert_eq!(app.palette.as_ref().map(|p| p.kind), Some(PaletteKind::Breakpoints), "switches from another palette");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn the_list_shows_specs_and_verdicts() {
        let (mut app, dir, mut fakes) = setup("vb-rows", Order::LaunchEarly);
        let a = six(&mut app);
        for line in [1, 3, 4] {
            toggle(&mut app, &a, line);
        }
        app.editor.set_breakpoint_spec(&a, 1, cond("i == 3"));
        app.editor.set_breakpoint_spec(&a, 3, logging("i={i}"));
        closed_with(&mut app, "z.log", 0, cond("z > 1"));
        // No session: an open row has no verdict, a closed one says so.
        let want = |verdicts: [&str; 3]| {
            vec![
                row("a.log:2", "if i == 3", verdicts[0]),
                row("a.log:4", "log i={i}", verdicts[1]),
                row("a.log:5", "", verdicts[2]),
                row("z.log:1", "if z > 1", "file closed"),
            ]
        };
        assert_eq!(rows(&app), want(["", "", ""]));
        let _ = running(&mut app, &mut fakes).await;
        answered(
            &mut app,
            &a,
            vec![1, 3, 4],
            vec![
                bp(json!({"verified": true, "line": 2})),
                bp(json!({"verified": false, "reason": "failed", "message": "bad\u{1b}[31m\nthing"})),
                bp(json!({"verified": false})),
            ],
        );
        assert_eq!(rows(&app), want(["verified", "failed: bad thing", "pending"]));
        answered(
            &mut app,
            &a,
            vec![1, 3, 4],
            vec![bp(json!({"verified": true, "line": 7})), bp(json!({"verified": true})), bp(json!({"verified": true}))],
        );
        assert_eq!(rows(&app)[0], row("a.log:2", "if i == 3", "verified, moved to line 7"));
        // Both texts, one line each; a failure with no message.
        app.editor.set_breakpoint_spec(
            &a,
            4,
            BreakpointSpec { condition: Some("c\u{1b}[0m".into()), log_message: Some("m".into()), ..Default::default() },
        );
        answered(
            &mut app,
            &a,
            vec![1, 3, 4],
            vec![bp(json!({"verified": true})), bp(json!({"verified": true})), bp(json!({"verified": false, "reason": "failed"}))],
        );
        assert_eq!(rows(&app)[2], row("a.log:5", "if c · log m", "failed"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn the_list_follows_answers_while_open() {
        use crate::actions::PaletteKind;
        let (mut app, dir, mut fakes) = setup("vb-follow", Order::LaunchEarly);
        let a = six(&mut app);
        toggle(&mut app, &a, 1);
        let _ = running(&mut app, &mut fakes).await;
        app.open_palette(PaletteKind::Breakpoints);
        assert_eq!(open_rows(&app), [row("a.log:2", "", "")]);
        answered(&mut app, &a, vec![1], vec![bp(json!({"id": 5, "verified": true}))]);
        assert_eq!(open_rows(&app), [row("a.log:2", "", "verified")], "an answer");
        changed(&mut app, "removed", json!({"id": 5, "verified": true}));
        assert_eq!(open_rows(&app), [row("a.log:2", "", "failed: removed by the debug adapter")], "an event");
        app.debug_ended(String::new());
        assert_eq!(open_rows(&app), [row("a.log:2", "", "")], "the end");
        assert_eq!(app.palette.as_ref().map(|p| p.kind), Some(PaletteKind::Breakpoints));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn remove_from_the_list_tells_the_adapter_at_once() {
        use crate::actions::PaletteKind;
        let (mut app, dir, mut fakes) = setup("vb-remove", Order::LaunchEarly);
        let a = six(&mut app);
        toggle(&mut app, &a, 1);
        toggle(&mut app, &a, 3);
        let z = closed_with(&mut app, "z.log", 0, BreakpointSpec::default());
        let mut fake = paused(&mut app, &mut fakes, &a, 5).await;
        app.open_palette(PaletteKind::Breakpoints);
        assert_eq!(open_rows(&app).len(), 3);
        press(&mut app, KeyCode::Down);
        app.handle_key(shift_delete());
        assert_eq!(app.palette.as_ref().map(|p| p.kind), Some(PaletteKind::Breakpoints), "still open");
        assert_eq!(open_rows(&app).len(), 2);
        assert_eq!(keys(&app, &a), [1]);
        // No tick in between.
        let set = fake.recv("setBreakpoints").await;
        assert_eq!((source(&set), entries(&set)), (a.to_string_lossy().into_owned(), json!([{"line": 2}])));
        // The selection stayed on the row now at its index: the closed file.
        app.handle_key(shift_delete());
        let set = fake.recv("setBreakpoints").await;
        assert_eq!((source(&set), entries(&set)), (z.to_string_lossy().into_owned(), json!([])));
        assert!(app.editor.closed_breakpoints().is_empty());
        assert_eq!(open_rows(&app), [row("a.log:2", "", "")]);
        app.on_tick();
        assert_quiet(&mut app, &mut fake, "q1.log").await;
        // A line already gone: the toast and nothing sent.
        app.debug_remove_breakpoint(a.clone(), 3);
        assert_eq!(last(&app), (Level::Info, "The breakpoint on a.log:4 is gone".to_string()));
        app.on_tick();
        assert_quiet(&mut app, &mut fake, "q2.log").await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn space_in_the_list_disables_a_breakpoint_and_the_palette_stays() {
        use crate::actions::PaletteKind;
        let (mut app, dir, mut fakes) = setup("vb-space", Order::LaunchEarly);
        let a = six(&mut app);
        toggle(&mut app, &a, 1);
        toggle(&mut app, &a, 3);
        let z = closed_with(&mut app, "z.log", 0, cond("z > 1"));
        let mut fake = paused(&mut app, &mut fakes, &a, 5).await;
        app.open_palette(PaletteKind::Breakpoints);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Char(' '));
        assert_eq!(app.palette.as_ref().map(|p| p.kind), Some(PaletteKind::Breakpoints), "still open");
        assert_eq!(app.palette.as_ref().map(|p| p.input.text.clone()), Some(String::new()), "the space was not typed");
        assert!(!spec_of(&app, &a, 3).enabled && spec_of(&app, &a, 1).enabled);
        assert_eq!(
            open_rows(&app),
            [row("a.log:2", "", ""), row("a.log:4", "", "disabled"), row("z.log:1", "if z > 1", "file closed")],
            "the refreshed rows"
        );
        // No tick in between.
        assert_eq!(entries(&fake.recv("setBreakpoints").await), json!([{"line": 2}]));
        // Space again enables it; a closed file's breakpoint can be disabled too.
        press(&mut app, KeyCode::Char(' '));
        assert_eq!(entries(&fake.recv("setBreakpoints").await), json!([{"line": 2}, {"line": 4}]));
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Char(' '));
        assert!(!app.editor.breakpoint_spec(&z, 0).unwrap().enabled);
        assert_eq!(open_rows(&app)[2], row("z.log:1", "if z > 1", "disabled"), "closed and disabled");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `caps()` and the five filters gdb 17.2 declares (18.1 adds `unhandled`, Ada exceptions without a handler), none by
    /// default, and one more that is.
    fn filters() -> Value {
        let mut c = caps();
        c["exceptionBreakpointFilters"] = json!([
            {"filter": "assert", "label": "Ada assertions", "supportsCondition": true},
            {"filter": "exception", "label": "Ada exceptions", "supportsCondition": true},
            {"filter": "throw", "label": "C++ exceptions, when thrown", "supportsCondition": true},
            {"filter": "rethrow", "label": "C++ exceptions, when re-thrown", "supportsCondition": true},
            {"filter": "catch", "label": "C++ exceptions, when caught", "supportsCondition": true},
            {"filter": "dflt", "label": "D", "default": true},
        ]);
        c
    }

    fn saved(filter: &str, on: bool) -> SavedFilter {
        SavedFilter { filter: filter.into(), label: format!("old {filter}"), on }
    }

    fn declared(filter: &str, label: &str, default: bool) -> ExceptionFilter {
        ExceptionFilter { filter: filter.into(), label: label.into(), default }
    }

    /// Like `running`, and the `setExceptionBreakpoints` seen before `configurationDone` is returned (and answered).
    async fn running_with_filters(app: &mut App, fakes: &mut UnboundedReceiver<FakeAdapter>) -> (FakeAdapter, Value) {
        app.perform(Action::Debug(DebugAction::Start));
        dap_until(app, |a| a.debug.active()).await;
        let mut fake = fakes.try_recv().expect("connected");
        let mut set = Value::Null;
        loop {
            let m = fake.next().await;
            if m["command"] == "setExceptionBreakpoints" {
                fake.respond(&m, Value::Null);
                set = m;
            } else if m["command"] == "configurationDone" {
                break;
            }
        }
        dap_until(app, |a| a.debug.phase() == Some(Phase::Running)).await;
        (fake, set)
    }

    fn filter_state(app: &App, adapter: &str) -> Vec<(String, bool)> {
        app.debug.exception_filters.get(adapter).map(|v| v.iter().map(|f| (f.filter.clone(), f.on)).collect()).unwrap_or_default()
    }

    fn sent_filters(m: &Value) -> Value {
        m["arguments"]["filters"].clone()
    }

    fn space() -> KeyEvent {
        KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE)
    }

    #[test]
    fn merge_filters_keeps_choices_and_follows_the_adapter() {
        let old = [saved("throw", true), saved("old", true), saved("catch", false)];
        let new = [
            declared("throw", "T", false),
            declared("catch", "C", true),
            declared("rethrow", "R", false),
            declared("rethrow", "again", true),
            declared("", "none", true),
        ];
        let want = vec![
            SavedFilter { filter: "throw".into(), label: "T".into(), on: true },
            SavedFilter { filter: "catch".into(), label: "C".into(), on: false },
            SavedFilter { filter: "rethrow".into(), label: "R".into(), on: false },
        ];
        assert_eq!(merge_filters(&old, &new), want);
        assert_eq!(filter_choices(&want), BTreeMap::from([("throw".into(), true), ("catch".into(), false), ("rethrow".into(), false)]));
    }

    #[tokio::test]
    async fn a_start_sends_the_saved_choices_and_rewrites_them() {
        let (mut app, dir, _fakes) = setup("ef-start", Order::LaunchEarly);
        let mut fakes = with_fake_adapters(&mut app, filters(), Order::LaunchEarly);
        app.debug.exception_filters.insert("fake".into(), vec![saved("throw", true), saved("catch", true), saved("gone", true)]);
        let (_fake, set) = running_with_filters(&mut app, &mut fakes).await;
        assert_eq!(sent_filters(&set), json!(["throw", "catch", "dflt"]));
        let want: Vec<(String, bool)> =
            [("assert", false), ("exception", false), ("throw", true), ("rethrow", false), ("catch", true), ("dflt", true)]
                .iter()
                .map(|(f, on)| (f.to_string(), *on))
                .collect();
        assert_eq!(filter_state(&app, "fake"), want);
        assert_eq!(app.debug.exception_filters["fake"][2].label, "C++ exceptions, when thrown", "the adapter's label");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn no_saved_entry_sends_the_defaults() {
        let (mut app, dir, _fakes) = setup("ef-default", Order::LaunchEarly);
        let mut fakes = with_fake_adapters(&mut app, filters(), Order::LaunchEarly);
        assert!(app.debug.exception_filters.is_empty());
        let (_fake, set) = running_with_filters(&mut app, &mut fakes).await;
        assert_eq!(sent_filters(&set), json!(["dflt"]));
        assert_eq!(filter_state(&app, "fake").len(), 6, "written afterwards");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn an_adapter_with_no_filters_leaves_no_entry() {
        let (mut app, dir, mut fakes) = setup("ef-none", Order::LaunchEarly);
        app.debug.exception_filters.insert("fake".into(), vec![saved("throw", true)]);
        let _ = running(&mut app, &mut fakes).await;
        assert!(app.debug.exception_filters.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn space_toggles_a_filter_and_tells_the_adapter_at_once() {
        use crate::actions::PaletteKind;
        let (mut app, dir, _fakes) = setup("ef-space", Order::LaunchEarly);
        let mut fakes = with_fake_adapters(&mut app, filters(), Order::LaunchEarly);
        let a = six(&mut app);
        let mut fake = paused(&mut app, &mut fakes, &a, 5).await;
        app.open_palette(PaletteKind::Breakpoints);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Down);
        app.handle_key(space());
        assert_eq!(app.palette.as_ref().map(|p| p.kind), Some(PaletteKind::Breakpoints), "still open");
        let item = app.palette.as_ref().unwrap().exception_filter_items()[2].clone();
        assert_eq!((item.filter.as_str(), item.on), ("throw", true));
        assert!(filter_state(&app, "fake").contains(&("throw".to_string(), true)));
        // No tick in between.
        let set = fake.recv("setExceptionBreakpoints").await;
        assert_eq!(sent_filters(&set), json!(["throw", "dflt"]));
        // A letter and a space: the query takes both.
        press(&mut app, KeyCode::Char('t'));
        app.handle_key(space());
        assert_eq!(app.palette.as_ref().unwrap().input.text, "t ");
        app.on_tick();
        assert_quiet(&mut app, &mut fake, "q1.log").await;
        // Cleared, Enter on the same row turns it off.
        press(&mut app, KeyCode::Backspace);
        press(&mut app, KeyCode::Backspace);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.palette.as_ref().map(|p| p.kind), Some(PaletteKind::Breakpoints), "still open");
        let set = fake.recv("setExceptionBreakpoints").await;
        assert_eq!(sent_filters(&set), json!(["dflt"]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_toggle_with_no_session_only_saves() {
        use crate::actions::PaletteKind;
        let (mut app, dir, _fakes) = setup("ef-nosession", Order::LaunchEarly);
        let mut fakes = with_fake_adapters(&mut app, filters(), Order::LaunchEarly);
        app.debug.exception_filters.insert("fake".into(), vec![saved("throw", false), saved("dflt", true)]);
        app.open_palette(PaletteKind::Breakpoints);
        app.handle_key(space());
        assert_eq!(filter_state(&app, "fake"), [("throw".to_string(), true), ("dflt".to_string(), true)]);
        assert!(fakes.try_recv().is_err(), "no adapter was started");
        let (_fake, set) = running_with_filters(&mut app, &mut fakes).await;
        assert_eq!(sent_filters(&set), json!(["throw", "dflt"]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_toggle_of_another_adapter_is_not_sent() {
        use crate::actions::PaletteKind;
        let (mut app, dir, _fakes) = setup("ef-other", Order::LaunchEarly);
        let mut fakes = with_fake_adapters(&mut app, filters(), Order::LaunchEarly);
        app.debug.exception_filters.insert("other".into(), vec![saved("x", false)]);
        let a = six(&mut app);
        let mut fake = paused(&mut app, &mut fakes, &a, 5).await;
        app.open_palette(PaletteKind::Breakpoints);
        let items: Vec<(String, String)> =
            app.palette.as_ref().unwrap().exception_filter_items().iter().map(|i| (i.adapter.clone(), i.filter.clone())).collect();
        assert_eq!(items.first().map(|i| i.0.as_str()), Some("fake"));
        assert_eq!(items.last(), Some(&("other".to_string(), "x".to_string())));
        for _ in 0..6 {
            press(&mut app, KeyCode::Down);
        }
        app.handle_key(space());
        assert_eq!(filter_state(&app, "other"), [("x".to_string(), true)]);
        app.on_tick();
        assert_quiet(&mut app, &mut fake, "q1.log").await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A selected root and a parked, configured child of the same adapter, both with the filter list declared.
    async fn filter_tree(name: &str) -> (App, PathBuf, FakeAdapter, FakeAdapter) {
        let (mut app, dir, _fakes) = setup(name, Order::LaunchEarly);
        let mut fakes = with_fake_adapters(&mut app, filters(), Order::LaunchEarly);
        let a = six(&mut app);
        let (mut root, _) = running_with_filters(&mut app, &mut fakes).await;
        fake_listen(&mut app);
        within("the stop", stop_at(&mut app, &mut root, 7, &a, 3)).await;
        within("suspended", dap_until(&mut app, |x| x.debug.suspended())).await;
        let mut child = child_of(&mut app, &mut fakes, &root, json!({"name": "kid"})).await;
        within("configured", child.recv("configurationDone")).await;
        assert_eq!(selected_id(&app), tree_rows(&app)[0].0, "the root is selected");
        (app, dir, root, child)
    }

    #[tokio::test]
    async fn a_filter_toggle_reaches_a_parked_child() {
        let (mut app, dir, mut root, mut child) = filter_tree("ef-child-toggle").await;
        app.debug_toggle_exception_filter("fake".into(), "throw".into());
        assert_eq!(sent_filters(&within("root", root.recv("setExceptionBreakpoints")).await), json!(["throw", "dflt"]));
        assert_eq!(sent_filters(&within("child", child.recv("setExceptionBreakpoints")).await), json!(["throw", "dflt"]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_parked_childs_start_keeps_the_saved_filters() {
        let (mut app, dir, _root, _child) = filter_tree("ef-child-start").await;
        app.debug_toggle_exception_filter("fake".into(), "throw".into());
        let before = filter_state(&app, "fake");
        assert_eq!(before.len(), 6);
        assert!(before.contains(&("throw".to_string(), true)));
        let child_id = SessionId(tree_rows(&app)[1].0);
        app.dap_msg(DapMsg {
            generation: app.workspace.generation,
            session: child_id,
            body: DapBody::Started { capabilities: Box::default() },
        });
        assert_eq!(filter_state(&app, "fake"), before);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn delete_and_edit_do_nothing_on_a_filter_row() {
        use crate::actions::PaletteKind;
        let (mut app, dir, _fakes) = setup("ef-delete", Order::LaunchEarly);
        let a = six(&mut app);
        toggle(&mut app, &a, 1);
        app.debug.exception_filters.insert("fake".into(), vec![saved("throw", false)]);
        app.open_palette(PaletteKind::Breakpoints);
        app.handle_key(shift_delete());
        app.handle_key(alt_shift_f8());
        assert_eq!(app.palette.as_ref().map(|p| p.kind), Some(PaletteKind::Breakpoints), "still open");
        assert!(app.dialog.is_none());
        assert_eq!(app.palette.as_ref().unwrap().exception_filter_items().len(), 1);
        assert_eq!(open_rows(&app), [row("a.log:2", "", "")]);
        assert_eq!(keys(&app, &a), [1]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn filter_labels_reach_the_list_through_one_line() {
        use crate::actions::PaletteKind;
        let (mut app, dir, _fakes) = setup("ef-label", Order::LaunchEarly);
        let mut c = caps();
        c["exceptionBreakpointFilters"] = json!([{"filter": "bad", "label": "bad\u{1b}[31m\nlabel"}, {"filter": "bare"}]);
        let mut fakes = with_fake_adapters(&mut app, c, Order::LaunchEarly);
        let _ = running_with_filters(&mut app, &mut fakes).await;
        assert_eq!(app.debug.exception_filters["fake"][0].label, "bad\u{1b}[31m\nlabel", "kept raw");
        app.open_palette(PaletteKind::Breakpoints);
        let labels: Vec<String> = app.palette.as_ref().unwrap().exception_filter_items().iter().map(|i| i.label.clone()).collect();
        assert_eq!(labels, [one_line("bad\u{1b}[31m\nlabel"), "bare".to_string()]);
        assert!(!labels[0].contains(['\u{1b}', '\n']), "{labels:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_root_switch_drops_the_old_roots_filters() {
        let (mut app, dir, _fakes) = setup("ef-root", Order::LaunchEarly);
        std::fs::create_dir_all(dir.join("other")).unwrap();
        let other = std::fs::canonicalize(dir.join("other")).unwrap();
        let generation = app.workspace.generation;
        let root = app.workspace.root.clone();
        app.session_loaded(generation, crate::workspace::Session { root, ..Default::default() }, vec![]);
        app.debug.exception_filters.insert("fake".into(), vec![saved("throw", true)]);
        assert_eq!(app.exception_filter_items().len(), 1);
        app.do_switch_root(other.clone());
        let generation = app.workspace.generation;
        app.session_loaded(generation, crate::workspace::Session { root: other, ..Default::default() }, vec![]);
        assert!(app.exception_filter_items().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn edit_from_the_list_opens_the_spec_dialog() {
        use crate::actions::PaletteKind;
        use crate::ui::dialog::DialogResult;
        let (mut app, dir) = test_app("vb-edit");
        let a = six(&mut app);
        toggle(&mut app, &a, 1);
        toggle(&mut app, &a, 3);
        let z = closed_with(&mut app, "z.log", 0, BreakpointSpec::default());
        at_line(&mut app, 1);
        app.open_palette(PaletteKind::Breakpoints);
        press(&mut app, KeyCode::Down);
        app.handle_key(alt_shift_f8());
        assert!(app.palette.is_none(), "the list closes");
        assert_eq!(
            app.dialog.as_ref().map(|d| d.id.clone()),
            Some(DialogId::DebugBreakpoint { path: a.clone(), line: 3 }),
            "the row, not the caret"
        );
        answer_dialog(&mut app, DialogResult::Choice(0));
        answer_dialog(&mut app, DialogResult::Text("i > 1".into()));
        assert_eq!((spec_of(&app, &a, 3), spec_of(&app, &a, 1)), (cond("i > 1"), BreakpointSpec::default()));
        assert_eq!(app.editor.active_buffer().unwrap().cursor_line_col().0, 1, "the caret stays");
        // The closed file's row.
        app.open_palette(PaletteKind::Breakpoints);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Down);
        app.handle_key(alt_shift_f8());
        assert_eq!(app.dialog.as_ref().map(|d| d.id.clone()), Some(DialogId::DebugBreakpoint { path: z.clone(), line: 0 }));
        answer_dialog(&mut app, DialogResult::Choice(0));
        answer_dialog(&mut app, DialogResult::Text("z > 0".into()));
        assert_eq!(app.editor.breakpoint_spec(&z, 0), Some(cond("z > 0")));
        assert!(app.editor.index_of(&z).is_none(), "still closed");
        let _ = std::fs::remove_dir_all(&dir);

        // With a session paused the answer is sent at once.
        let (mut app, dir, mut fakes) = setup("vb-edit-live", Order::LaunchEarly);
        let a = six(&mut app);
        toggle(&mut app, &a, 1);
        let mut fake = paused(&mut app, &mut fakes, &a, 5).await;
        app.open_palette(PaletteKind::Breakpoints);
        app.handle_key(alt_shift_f8());
        answer_dialog(&mut app, DialogResult::Choice(0));
        answer_dialog(&mut app, DialogResult::Text("i == 2".into()));
        let set = fake.recv("setBreakpoints").await;
        assert_eq!(entries(&set), json!([{"line": 2, "condition": "i == 2"}]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn enter_on_a_row_jumps_there() {
        use crate::actions::PaletteKind;
        let (mut app, dir) = test_app("vb-enter");
        let a = six(&mut app);
        toggle(&mut app, &a, 1);
        toggle(&mut app, &a, 3);
        let z = closed_with(&mut app, "z.log", 2, BreakpointSpec::default());
        std::fs::write(&z, "z0\nz1\nz2\n").unwrap();
        at_line(&mut app, 0);
        app.open_palette(PaletteKind::Breakpoints);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Enter);
        assert!(app.palette.is_none());
        assert_eq!(app.editor.active_buffer().unwrap().cursor_line_col().0, 3);
        app.open_palette(PaletteKind::Breakpoints);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Enter);
        handle_next(&mut app, |m| matches!(m, AppMsg::FileLoaded { .. })).await;
        assert_eq!(app.editor.active_path(), Some(z.as_path()));
        assert_eq!(app.editor.active_buffer().unwrap().cursor_line_col().0, 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn run_to_cursor_adds_no_row() {
        let (mut app, dir, mut fakes) = setup("vb-run-to", Order::LaunchEarly);
        let a = six(&mut app);
        toggle(&mut app, &a, 1);
        let mut fake = paused(&mut app, &mut fakes, &a, 4).await;
        let only = [row("a.log:2", "", "")];
        assert_eq!(rows(&app), only);
        at_line(&mut app, 4);
        run_to_cursor(&mut app);
        let set = fake.recv("setBreakpoints").await;
        assert_eq!(entries(&set), json!([{"line": 2}, {"line": 5}]));
        assert_eq!(rows(&app), only, "before the answer");
        answer(&fake, &set, json!([{"id": 1, "verified": true, "line": 2}, {"id": 9, "verified": true, "line": 5}]));
        placed(&mut app).await;
        assert_eq!(rows(&app), [row("a.log:2", "", "verified")], "after it");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn vm_rss_kb_reads_the_status_line() {
        let status = "Name:\tgdb\nVmHWM:\t  2000 kB\nVmRSS:\t 1048576 kB\nThreads:\t3\n";
        assert_eq!(vm_rss_kb(status), Some(1_048_576));
        assert_eq!(vm_rss_kb("Name:\tgdb\nVmHWM:\t  2000 kB\n"), None);
        assert_eq!(vm_rss_kb("VmRSS:\t abc kB\n"), None);
    }

    #[test]
    fn mem_watch_asks_once_a_second() {
        let t0 = Instant::now();
        let mut w = MemWatch::default();
        assert!(w.ask(t0));
        assert!(!w.ask(t0 + Duration::from_millis(10)), "a read is in flight");
        assert!(!w.ask(t0 + Duration::from_millis(5000)), "a slow read is still in flight");
        w.answered(Some(1));
        assert!(!w.ask(t0 + Duration::from_millis(999)));
        assert!(w.ask(t0 + Duration::from_millis(1000)));
    }

    #[test]
    fn mem_watch_warns_at_one_gib_once() {
        let mut w = MemWatch::default();
        assert_eq!(w.answered(Some(1_048_575)), None);
        assert_eq!(w.answered(Some(1_048_576)), Some(1 << 30));
        assert_eq!(w.answered(Some(4_000_000)), None);
        let t0 = Instant::now();
        assert!(w.ask(t0));
        assert_eq!(w.answered(None), None);
        assert!(w.ask(t0 + Duration::from_millis(1000)), "a failed read clears `asking`");
    }

    #[tokio::test]
    async fn memory_warns_once_per_session() {
        let (mut app, dir, _fakes, _fake) = live("debug-mem", Order::LaunchDeferred).await;
        let (generation, session) = (app.workspace.generation, app.debug.session.as_ref().unwrap().id);
        let before = app.notifications.len();
        app.debug_adapter_memory_read(generation, SessionId(session.0 + 1), Some(2_000_000));
        assert_eq!(app.notifications.len(), before, "another session's reading raised a toast");
        app.debug_adapter_memory_read(generation + 1, session, Some(2_000_000));
        assert_eq!(app.notifications.len(), before, "an old generation's reading raised a toast");
        app.debug_adapter_memory_read(generation, session, Some(1_100_000));
        assert_eq!(app.notifications.len(), before + 1, "the live session's reading did not warn");
        let (level, text) = last(&app);
        assert_eq!(level, Level::Warn);
        assert!(text.starts_with("Debug adapter memory is at 1.0 GiB"), "{text}");
        app.debug_adapter_memory_read(generation, session, Some(1_100_000));
        app.debug_adapter_memory_read(generation, session, Some(4_000_000));
        assert_eq!(app.notifications.len(), before + 1, "a second warning in the same session");
        std::fs::remove_dir_all(dir).ok();
    }

    /// Fake adapter only: it has no pid, so no read is asked for and `MemWatch` stays idle.
    #[tokio::test]
    async fn memory_watch_ignores_an_adapter_without_a_pid() {
        let (mut app, dir, _fakes, _fake) = live("debug-mem-pid", Order::LaunchDeferred).await;
        assert_eq!(app.debug.session.as_ref().unwrap().client.pid(), None);
        app.debug_adapter_memory(Instant::now());
        assert!(!app.debug.session.as_ref().unwrap().mem.asking, "a read was asked for");
        std::fs::remove_dir_all(dir).ok();
    }

    // ---- Attach to Process (yman 475) ----

    fn proc_info(pid: u32, user: &str, cmdline: &str) -> procs::ProcInfo {
        procs::ProcInfo { pid, ppid: 1, uid: 1000, user: user.into(), comm: "x".into(), cmdline: cmdline.into() }
    }

    /// The newest pick's list, as the background read would send it.
    fn deliver(app: &mut App, items: Vec<procs::ProcInfo>, scope: Option<u8>) {
        let (generation, seq) = (app.workspace.generation, app.debug.pick_seq);
        app.debug_processes(generation, seq, items, scope);
    }

    fn proc_rows(app: &App) -> Vec<ProcessItem> {
        app.palette.as_ref().unwrap().process_items().to_vec()
    }

    /// The picker over `pid` (this process, so `comm` exists), chosen with Enter; gdb is the fake.
    async fn attach_chosen(name: &str, scope: Option<u8>) -> (App, PathBuf, UnboundedReceiver<FakeAdapter>, FakeAdapter, u32) {
        let (mut app, dir) = test_app(name);
        let mut fakes = with_fake_adapters(&mut app, caps(), Order::LaunchDeferred);
        app.config.debug.adapters.insert("gdb".into(), AdapterOverride { command: Some(vec!["sh".into()]), ..Default::default() });
        let pid = std::process::id();
        app.perform(Action::Debug(DebugAction::Attach));
        deliver(&mut app, vec![proc_info(pid, "me", "jetl-test")], scope);
        press(&mut app, KeyCode::Enter);
        dap_until(&mut app, |a| a.debug.session.is_some()).await;
        let fake = fakes.try_recv().expect("an adapter was connected");
        (app, dir, fakes, fake, pid)
    }

    #[tokio::test]
    async fn attach_opens_the_picker_and_drops_a_stale_list() {
        let (mut app, dir) = test_app("attach-picker");
        app.perform(Action::Debug(DebugAction::Attach));
        let p = app.palette.as_ref().unwrap();
        assert_eq!(p.kind, PaletteKind::Processes);
        assert!(p.process_items().is_empty());
        let (generation, seq) = (app.workspace.generation, app.debug.pick_seq);
        let item = proc_info(4242, "me", "sleep\u{1b}[31m 300");
        app.debug_processes(generation, seq - 1, vec![item.clone()], Some(1));
        assert!(proc_rows(&app).is_empty(), "an older pick's list was shown");
        assert_eq!(app.debug.ptrace_scope, None);
        app.debug_processes(generation + 1, seq, vec![item.clone()], Some(1));
        assert!(proc_rows(&app).is_empty(), "an older generation's list was shown");
        app.debug_processes(generation, seq, vec![item], Some(1));
        assert_eq!(proc_rows(&app), [ProcessItem { pid: 4242, user: "me".into(), command: "sleep 300".into() }]);
        assert_eq!(app.debug.ptrace_scope, Some(1));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn choosing_a_process_attaches_and_stop_detaches() {
        let (mut app, dir, _fakes, mut fake, pid) = attach_chosen("attach-choose", Some(1)).await;
        assert_eq!(app.debug.session.as_ref().unwrap().request, StartRequest::Attach);
        let attach = fake.recv("attach").await;
        assert_eq!(attach["arguments"], json!({"pid": pid}));
        let comm = procs::comm(Path::new(procs::PROC), pid).unwrap();
        assert!(texts(&app).contains(&format!("Debugging process {pid} ({comm}) with gdb")), "{:?}", texts(&app));
        let mut seen = Vec::new();
        recv_noting(&mut fake, "configurationDone", &mut seen).await;
        dap_until(&mut app, |a| a.debug.phase() == Some(Phase::Running)).await;
        ctrl_f2(&mut app);
        let disconnect = recv_noting(&mut fake, "disconnect", &mut seen).await;
        assert!(!seen.iter().any(|c| c == "terminate"), "terminate would kill the attached process: {seen:?}");
        assert_eq!(disconnect["arguments"], json!({"terminateDebuggee": false}));
        fake.respond(&disconnect, Value::Null);
        dap_until(&mut app, gone).await;
        assert_eq!(last(&app), (Level::Info, "Debug session stopped; the process was detached".to_string()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_refused_attach_names_ptrace_scope() {
        let (mut app, dir, _fakes, mut fake, pid) = attach_chosen("attach-refused", Some(1)).await;
        loop {
            if fake.next().await["command"] == "configurationDone" {
                break;
            }
        }
        dap_until(&mut app, |a| a.debug.phase() == Some(Phase::Running)).await;
        let first = fake.recv("threads").await;
        fake.respond(&first, empty());
        handle_next(&mut app, |m| matches!(m, AppMsg::Dap(_))).await;
        let second = fake.recv("threads").await;
        fake.respond(&second, empty());
        dap_until(&mut app, proven).await;
        assert_eq!(last(&app), (Level::Warn, procs::attach_failed_text(Some(i64::from(pid)), Some(1))));
        assert_eq!(not_started(&app), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn escape_drops_the_pick() {
        let (mut app, dir) = test_app("attach-escape");
        app.perform(Action::Debug(DebugAction::Attach));
        let seq = app.debug.pick_seq;
        press(&mut app, KeyCode::Esc);
        assert!(app.debug.pick.is_none());
        assert!(app.palette.is_none());
        app.debug_processes(app.workspace.generation, seq, vec![proc_info(1, "me", "x")], Some(1));
        assert_eq!(app.debug.ptrace_scope, None, "a dropped pick's list was used");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn another_palette_or_a_newer_pick_drops_the_callback() {
        let (mut app, dir) = test_app("attach-replaced");
        app.perform(Action::Debug(DebugAction::Attach));
        app.open_palette(PaletteKind::Actions);
        assert!(app.debug.pick.is_none());
        app.perform(Action::Debug(DebugAction::Attach));
        let first = app.debug.pick.as_ref().unwrap().seq;
        app.debug_pick_process(Box::new(|_, _| {}));
        assert!(app.debug.pick.as_ref().unwrap().seq > first);
        app.debug_root_changed();
        assert!(app.debug.pick.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_custom_callback_gets_the_pid() {
        let (mut app, dir) = test_app("attach-callback");
        app.debug_pick_process(Box::new(|app, pid| app.notify(Level::Info, format!("got {pid}"))));
        deliver(&mut app, vec![proc_info(4242, "me", "sleep 300")], None);
        press(&mut app, KeyCode::Enter);
        assert_eq!(last(&app), (Level::Info, "got 4242".to_string()));
        assert!(app.debug.session.is_none() && !app.debug.starting());
        assert!(app.debug.pick.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn launch_attach_refuses_while_a_session_runs() {
        let (mut app, dir, _fakes, _fake) = gdb_running("attach-refuse-live").await;
        let id = app.debug.session.as_ref().unwrap().id;
        let p = Prepared {
            name: "x".into(),
            adapter: AdapterConfig {
                name: "gdb".into(),
                command: vec!["sh".into()],
                languages: vec![],
                launch: json!({}),
                exact_env: false,
                install_hint: "",
                transport: Transport::Stdio,
                address: None,
            },
            launch: json!({}),
            build: None,
            test: None,
            request: StartRequest::Launch,
            not_started: String::new(),
            pick_process: false,
        };
        app.debug_launch_attach(p, 1);
        assert_eq!(last(&app), (Level::Info, "Attach cancelled: another debug session started".to_string()));
        assert_eq!(app.debug.session.as_ref().unwrap().id, id);
        assert_eq!(app.debug.session.as_ref().unwrap().request, StartRequest::Launch);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_run_toml_attach_block_sends_attach() {
        let (mut app, dir) = test_app("attach-block");
        let mut fakes = with_fake_adapters(&mut app, caps(), Order::LaunchDeferred);
        let toml = "[[configs]]\nname = \"demo\"\ncommand = [\"./demo\"]\n\n[debug.demo]\nadapter = \"fake\"\nrequest = \"attach\"\nlaunch = { pid = 77 }\n";
        write_run_toml(&app, toml);
        let mut fake = start(&mut app, &mut fakes).await;
        let attach = fake.recv("attach").await;
        assert_eq!(attach["arguments"], json!({"pid": 77}));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_gone_process_is_not_attached() {
        let job = AttachJob { root: PathBuf::from("/"), debug: DebugConfig::default(), pid: u32::MAX };
        assert_eq!(prepare_attach(job).unwrap_err(), format!("Process {} has exited", u32::MAX));
    }

    /// A gdb adapter that is the fake, with `.vscode/launch.json` holding `configurations` and `name` selected.
    fn launch_json_app(name: &str, configurations: &str, selected: &str) -> (App, PathBuf, UnboundedReceiver<FakeAdapter>) {
        let (mut app, dir) = test_app(name);
        let fakes = with_fake_adapters(&mut app, caps(), Order::LaunchDeferred);
        app.config.debug.adapters.insert("gdb".into(), AdapterOverride { command: Some(vec!["sh".into()]), ..Default::default() });
        let vscode = app.workspace.root.join(".vscode");
        std::fs::create_dir_all(&vscode).unwrap();
        std::fs::write(vscode.join("launch.json"), format!("{{\n // c\n \"configurations\": [{configurations}],\n}}\n")).unwrap();
        app.run.selected = Some(selected.into());
        (app, dir, fakes)
    }

    fn picker_open(a: &App) -> bool {
        a.palette.as_ref().is_some_and(|p| p.kind == PaletteKind::Processes)
    }

    const PICK_ENTRY: &str = r#"{"name": "att", "type": "cppdbg", "request": "attach", "program": "${workspaceFolder}/demo",
        "processId": "${command:pickProcess}", "MIMode": "gdb"}"#;

    #[tokio::test]
    async fn a_launch_json_entry_launches_under_gdb() {
        let entry = r#"{"name": "(gdb) Launch", "type": "cppdbg", "request": "launch", "program": "${workspaceFolder}/demo",
            "args": ["a"], "stopAtEntry": false, "cwd": "${workspaceFolder}/sub", "environment": [{"name": "A", "value": "1"}],
            "MIMode": "gdb", "miDebuggerPath": "/usr/bin/gdb"}"#;
        let (mut app, dir, mut fakes) = launch_json_app("lj-launch", entry, "(gdb) Launch");
        let root = app.workspace.root.clone();
        std::fs::create_dir_all(root.join("sub")).unwrap();
        let mut fake = start(&mut app, &mut fakes).await;
        let launch = fake.recv("launch").await;
        let a = &launch["arguments"];
        assert_eq!(a["program"], json!(root.join("demo").to_string_lossy()));
        assert_eq!(a["args"], json!(["a"]));
        assert_eq!(a["cwd"], json!(root.join("sub").to_string_lossy()));
        assert_eq!(a["env"]["A"], json!("1"));
        assert!(a["env"]["PATH"].is_string(), "gdb takes the exact environment: {a}");
        assert_eq!(a["stopAtBeginningOfMainSubprogram"], json!(false));
        assert!(texts(&app).contains(&"Debugging (gdb) Launch with gdb".to_string()), "{:?}", texts(&app));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn run_toml_wins_a_name_clash() {
        let entry = r#"{"name": "demo", "type": "gdb", "request": "launch", "program": "${workspaceFolder}/other"}"#;
        let (mut app, dir, mut fakes) = launch_json_app("lj-clash", entry, "demo");
        write_run_toml(&app, DEMO);
        let mut fake = start(&mut app, &mut fakes).await;
        let launch = fake.recv("launch").await;
        let root = app.workspace.root.clone();
        assert_eq!(launch["arguments"]["program"], json!(root.join("demo").to_string_lossy()));
        assert!(texts(&app).contains(&"Debugging demo with fake".to_string()), "{:?}", texts(&app));
        app.load_run_tasks();
        handle_next(&mut app, |m| matches!(m, AppMsg::RunTasks { .. })).await;
        let demos: Vec<Origin> = app.run.tasks.iter().filter(|t| t.name == "demo").map(|t| t.origin).collect();
        assert_eq!(demos, [Origin::Project]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn debug_tables_never_apply_to_a_launch_json_entry() {
        // A `[debug.lj]` table without a task of that name must not give the launch.json entry `lj` its block.
        let entry = r#"{"name": "lj", "type": "gdb", "request": "launch", "program": "${workspaceFolder}/real"}"#;
        let (mut app, dir, mut fakes) = launch_json_app("lj-tables", entry, "lj");
        write_run_toml(&app, "[debug.lj]\nadapter = \"fake\"\nlaunch = { program = \"${workspaceFolder}/table\" }\n");
        let mut fake = start(&mut app, &mut fakes).await;
        let launch = fake.recv("launch").await;
        let root = app.workspace.root.clone();
        assert_eq!(launch["arguments"]["program"], json!(root.join("real").to_string_lossy()));
        assert!(texts(&app).contains(&"Debugging lj with gdb".to_string()), "{:?}", texts(&app));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn an_unsupported_entry_refuses() {
        let entry = r#"{"name": "Python: Current File", "type": "debugpy", "request": "launch", "program": "${file}"}"#;
        let (mut app, dir, _fakes) = launch_json_app("lj-unsupported", entry, "Python: Current File");
        shift_f9(&mut app);
        dap_until(&mut app, |a| !a.debug.starting()).await;
        assert_eq!(
            last(&app),
            (
                Level::Warn,
                "Cannot debug 'Python: Current File': launch.json type debugpy is not supported; jetl debugs type cppdbg (MIMode gdb) and type gdb with gdb"
                    .to_string()
            )
        );
        assert!(app.debug.session.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_pick_process_entry_opens_the_picker() {
        let (mut app, dir, mut fakes) = launch_json_app("lj-pick", PICK_ENTRY, "att");
        shift_f9(&mut app);
        dap_until(&mut app, picker_open).await;
        assert!(!app.debug.starting());
        let pid = std::process::id();
        deliver(&mut app, vec![proc_info(pid, "me", "jetl-test")], Some(1));
        press(&mut app, KeyCode::Enter);
        dap_until(&mut app, |a| a.debug.session.is_some()).await;
        let mut fake = fakes.try_recv().expect("an adapter was connected");
        let attach = fake.recv("attach").await;
        let root = app.workspace.root.clone();
        assert_eq!(attach["arguments"], json!({"pid": pid, "program": root.join("demo").to_string_lossy()}));
        assert_eq!(app.debug.session.as_ref().unwrap().request, StartRequest::Attach);
        assert!(texts(&app).iter().all(|t| t != "Attach cancelled: another debug session started"), "{:?}", texts(&app));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn escape_on_the_pick_starts_nothing() {
        let (mut app, dir, _fakes) = launch_json_app("lj-pick-escape", PICK_ENTRY, "att");
        shift_f9(&mut app);
        dap_until(&mut app, picker_open).await;
        let before = texts(&app);
        press(&mut app, KeyCode::Esc);
        assert!(app.palette.is_none() && app.debug.pick.is_none());
        tokio::task::yield_now().await;
        assert!(app.debug.session.is_none() && !app.debug.starting());
        assert_eq!(texts(&app), before, "Escape says nothing");
        shift_f9(&mut app);
        dap_until(&mut app, picker_open).await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_run_toml_attach_block_can_pick() {
        let toml = "[[configs]]\nname = \"demo\"\ncommand = [\"./demo\"]\n\n[debug.demo]\nadapter = \"fake\"\nrequest = \"attach\"\nlaunch = { pid = \"${command:pickProcess}\" }\n";
        let (mut app, dir) = test_app("lj-toml-pick");
        let mut fakes = with_fake_adapters(&mut app, caps(), Order::LaunchDeferred);
        write_run_toml(&app, toml);
        shift_f9(&mut app);
        dap_until(&mut app, picker_open).await;
        assert!(!app.debug.starting() && app.debug.session.is_none());
        press(&mut app, KeyCode::Esc);
        write_run_toml(&app, &toml.replace("request = ", "build = [\"true\"]\nrequest = "));
        shift_f9(&mut app);
        dap_until(&mut app, |a| !a.debug.starting()).await;
        assert_eq!(
            last(&app),
            (Level::Warn, "Cannot debug 'demo': an attach that asks for its process cannot have a build step".to_string())
        );
        assert!(!picker_open(&app) && fakes.try_recv().is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_numeric_attach_entry_attaches_at_once() {
        let entry = r#"{"name": "att", "type": "gdb", "request": "attach", "processId": "4242"}"#;
        let (mut app, dir, mut fakes) = launch_json_app("lj-numeric", entry, "att");
        let mut fake = start(&mut app, &mut fakes).await;
        let attach = fake.recv("attach").await;
        assert_eq!(attach["arguments"], json!({"pid": 4242}));
        assert!(!picker_open(&app));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- inline values (yman 457) ----

    const ADD_RS: &str = "fn add(a: i32, b: i32) -> i32 {\n    let sum = a + b;\n    sum\n}\nfn main() {\n    add(1, 2);\n}\n";

    /// Paused in `add` (m.rs:3, 1-based) over `main` (m.rs:6) with the key on and the Debug window hidden. The index of
    /// the buffer of m.rs is the last item. `p` is a watch.
    async fn inline_paused(name: &str) -> (App, PathBuf, FakeAdapter, usize) {
        let (mut app, dir) = test_app(name);
        let mut fakes = with_fake_adapters(&mut app, caps(), Order::LaunchEarly);
        app.config.debug.inline_values = true;
        write_run_toml(&app, DEMO);
        let m = load(&mut app, "m.rs", ADD_RS);
        let (mut fake, _) = running(&mut app, &mut fakes).await;
        app.debug_panel.set_watches(&["p".to_string()]);
        let frames = vec![frame_at(0, "add", &m, 3), frame_at(1, "main", &m, 6)];
        stop_listed(&mut app, &mut fake, 7, frames, json!([{"id": 7, "name": "t"}])).await;
        pump_until(&mut app, |x| point(x).is_some()).await;
        app.layout.hide(ToolWindowId::Debug);
        let i = app.editor.index_of(&m).unwrap();
        (app, dir, fake, i)
    }

    fn inline_children(reference: i64) -> Value {
        match reference {
            1 => json!({"variables": [
                {"name": "a", "value": "1", "type": "int", "variablesReference": 0},
                {"name": "b", "value": "2", "type": "int", "variablesReference": 0}]}),
            2 => json!({"variables": [{"name": "sum", "value": "3", "type": "int", "variablesReference": 0}]}),
            _ => json!({"variables": []}),
        }
    }

    fn values(app: &App, i: usize) -> Vec<(usize, String)> {
        app.editor.buffers[i].inline_values.iter().map(|(l, v)| (l, v.label.clone())).collect()
    }

    fn pairs(v: &[(usize, &str)]) -> Vec<(usize, String)> {
        v.iter().map(|(l, s)| (*l, s.to_string())).collect()
    }

    /// The tick asks `scopes` (the window is hidden), gdb answers, the two open scopes are read, `children` answers them.
    async fn read_inline(app: &mut App, fake: &mut FakeAdapter, children: fn(i64) -> Value) {
        app.debug_sync_vars();
        let req = fake.recv("scopes").await;
        fake.respond(&req, gdb_scopes());
        pump_until(app, |a| a.debug_panel.var_count() >= 3).await;
        let refs = answer_scopes(fake, children).await;
        assert_eq!(refs, [1, 2], "Registers (3) is not read");
        pump_until(app, |a| a.debug_panel.auto_loaded() == 3).await;
    }

    #[tokio::test]
    async fn inline_values_arrive_with_the_window_hidden() {
        let (mut app, dir, mut fake, i) = inline_paused("inline-hidden").await;
        assert!(values(&app, i).is_empty());
        app.debug_sync_vars();
        let req = fake.recv("scopes").await;
        assert_eq!(req["arguments"], json!({"frameId": 0}), "asked with the window hidden");
        fake.respond(&req, gdb_scopes());
        pump_until(&mut app, |a| a.debug_panel.var_count() >= 3).await;
        let refs = answer_scopes(&mut fake, inline_children).await;
        assert_eq!(refs, [1, 2]);
        pump_until(&mut app, |a| a.debug_panel.auto_loaded() == 3).await;
        assert_eq!(values(&app, i), pairs(&[(0, "a = 1, b = 2"), (1, "sum = 3, a = 1, b = 2"), (2, "sum = 3")]));
        let sent = sent_since(&mut fake).await;
        assert!(sent.iter().all(|c| c != "evaluate"), "no watch is evaluated while hidden: {sent:?}");
        app.layout.show(ToolWindowId::Debug);
        app.debug_sync_vars();
        assert_eq!(fake.recv("evaluate").await["arguments"]["expression"], "p", "the watch was waiting for the window");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn inline_values_follow_the_frame_and_clear_on_resume_and_stop() {
        let (mut app, dir, mut fake, i) = inline_paused("inline-follow").await;
        read_inline(&mut app, &mut fake, inline_children).await;
        assert_eq!(values(&app, i).len(), 3);
        // Another frame: the values go at once.
        app.layout.show(ToolWindowId::Debug);
        in_frames(&mut app);
        press(&mut app, KeyCode::Down);
        assert_eq!(app.debug_panel.selected_frame().unwrap().id, 1);
        assert!(values(&app, i).is_empty(), "the frame changed");
        // Back to the first frame, which asks its scopes again.
        press(&mut app, KeyCode::Up);
        assert_eq!(app.debug_panel.selected_frame().unwrap().id, 0);
        app.layout.hide(ToolWindowId::Debug);
        app.focus.set(PanelId::Editor);
        let m = app.editor.buffers[i].path.clone().unwrap();
        // A step clears them until the next stop.
        press(&mut app, F8);
        step_stop(&mut app, &mut fake, &m, 3).await;
        assert!(values(&app, i).is_empty(), "nothing before the new stop's answers");
        read_inline(&mut app, &mut fake, inline_children).await;
        assert_eq!(values(&app, i).len(), 3, "back at the new stop");
        app.perform(Action::Debug(DebugAction::Stop));
        fake.recv("terminate").await;
        fake.recv("disconnect").await;
        dap_until(&mut app, gone).await;
        assert!(values(&app, i).is_empty(), "the session ended");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_resume_clears_the_values_at_once() {
        let (mut app, dir, mut fake, i) = inline_paused("inline-resume").await;
        read_inline(&mut app, &mut fake, inline_children).await;
        assert_eq!(values(&app, i).len(), 3);
        app.focus.set(PanelId::Editor);
        press(&mut app, F8);
        let req = fake.recv("next").await;
        fake.respond(&req, json!({}));
        pump_until(&mut app, |a| point(a).is_none() && a.debug.phase() == Some(Phase::Running)).await;
        assert!(values(&app, i).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_shadowed_value_shows_only_on_the_frame_line() {
        fn shadowed(reference: i64) -> Value {
            match reference {
                2 => json!({"variables": [
                    {"name": "sum", "value": "7", "type": "int", "variablesReference": 0},
                    {"name": "sum #2", "value": "3", "type": "int", "variablesReference": 0}]}),
                r => inline_children(r),
            }
        }
        let (mut app, dir, mut fake, i) = inline_paused("inline-shadow").await;
        app.debug_sync_vars();
        let req = fake.recv("scopes").await;
        fake.respond(&req, gdb_scopes());
        pump_until(&mut app, |a| a.debug_panel.var_count() >= 3).await;
        answer_scopes(&mut fake, shadowed).await;
        pump_until(&mut app, |a| a.debug_panel.auto_loaded() == 4).await;
        assert_eq!(values(&app, i), pairs(&[(0, "a = 1, b = 2"), (1, "a = 1, b = 2"), (2, "sum = 7")]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn an_edit_clears_and_the_values_return_at_the_adapter_line() {
        let (mut app, dir, mut fake, i) = inline_paused("inline-edit").await;
        read_inline(&mut app, &mut fake, inline_children).await;
        let b = &mut app.editor.buffers[i];
        b.apply(vec![crate::editor::undo::Change::insert(0, "// x\n")], crate::editor::selection::Selection::point(5), TxKind::Other);
        assert!(values(&app, i).is_empty(), "an edit drops them");
        app.debug_sync_vars();
        assert_eq!(
            values(&app, i),
            pairs(&[(1, "a = 1, b = 2"), (2, "sum = 3, a = 1, b = 2")]),
            "the adapter still says line 3, now `let sum`; `fn add` starts at line 1"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "lang-cpp")]
    const Q_CPP: &str = "#include <cstdio>\nstruct Point { int x; int y; };\nstruct Acc {\n    int total = 0;\n    Point origin{3, 4};\n    int add(int n) {\n        int before = total;\n        total += n;\n        Point p{n, n + 1};\n        return before + p.x + origin.y + this->total;\n    }\n};\nint main() {\n    Acc acc;\n    Acc *pa = &acc;\n    acc.add(1);\n    pa->add(2);\n    std::printf(\"%d\\n\", acc.total);\n    return 0;\n}\n";

    #[cfg(feature = "lang-cpp")]
    /// Paused in `Acc::add` (q.cpp:10, 1-based) with the key on and the Debug window hidden; the buffer's index.
    async fn inline_paused_cpp(name: &str) -> (App, PathBuf, FakeAdapter, usize) {
        let (mut app, dir) = test_app(name);
        let mut fakes = with_fake_adapters(&mut app, caps(), Order::LaunchEarly);
        app.config.debug.inline_values = true;
        write_run_toml(&app, DEMO);
        let q = load(&mut app, "q.cpp", Q_CPP);
        let (mut fake, _) = running(&mut app, &mut fakes).await;
        stop_listed(&mut app, &mut fake, 7, vec![frame_at(0, "add", &q, 10)], json!([{"id": 7, "name": "t"}])).await;
        pump_until(&mut app, |a| point(a).is_some()).await;
        app.layout.hide(ToolWindowId::Debug);
        let i = app.editor.index_of(&q).unwrap();
        (app, dir, fake, i)
    }

    #[cfg(feature = "lang-cpp")]
    fn cpp_children(reference: i64) -> Value {
        match reference {
            1 => json!({"variables": [
                {"name": "this", "value": "0x1000", "type": "Acc *", "variablesReference": 4},
                {"name": "n", "value": "1", "type": "int", "variablesReference": 0}]}),
            2 => json!({"variables": [
                {"name": "before", "value": "0", "type": "int", "variablesReference": 0},
                {"name": "p", "value": "", "type": "Point", "variablesReference": 5}]}),
            _ => json!({"variables": []}),
        }
    }

    #[cfg(feature = "lang-cpp")]
    /// `read_inline` for `cpp_children`, which holds four variables.
    async fn read_inline_cpp(app: &mut App, fake: &mut FakeAdapter) {
        app.debug_sync_vars();
        let req = fake.recv("scopes").await;
        fake.respond(&req, gdb_scopes());
        pump_until(app, |a| a.debug_panel.var_count() >= 3).await;
        answer_scopes(fake, cpp_children).await;
        pump_until(app, |a| a.debug_panel.auto_loaded() == 4).await;
    }

    #[cfg(feature = "lang-cpp")]
    /// The `*this` evaluate and the `variables` request on its reference 9, answered with `members`.
    async fn answer_this(app: &mut App, fake: &mut FakeAdapter, members: Value) {
        let req = fake.recv("evaluate").await;
        assert_eq!(req["arguments"], json!({"expression": "*this", "frameId": 0, "context": "hover"}));
        fake.respond(&req, json!({"result": "", "variablesReference": 9}));
        pump_until(app, |a| a.debug.inline_extra.revision >= 1).await;
        let req = fake.recv("variables").await;
        assert_eq!(req["arguments"]["variablesReference"], 9);
        fake.respond(&req, json!({"variables": members}));
        pump_until(app, |a| a.debug.inline.is_some_and(|k| k.extra >= 2)).await;
    }

    #[cfg(feature = "lang-cpp")]
    fn label_at(app: &App, i: usize, line: usize) -> String {
        values(app, i).into_iter().find(|(l, _)| *l == line).map(|(_, s)| s).unwrap_or_default()
    }

    #[cfg(feature = "lang-cpp")]
    #[tokio::test]
    async fn inline_members_come_from_this() {
        let (mut app, dir, mut fake, i) = inline_paused_cpp("inline-this").await;
        read_inline_cpp(&mut app, &mut fake).await;
        answer_this(
            &mut app,
            &mut fake,
            json!([{"name": "total", "value": "1", "variablesReference": 0}, {"name": "origin", "value": "", "variablesReference": 10}]),
        )
        .await;
        let before = label_at(&app, i, 6);
        assert!(before.contains("before = 0") && before.contains("total = 1"), "`before = total;`: {before}");
        assert!(label_at(&app, i, 9).contains("origin = {…}"), "{}", label_at(&app, i, 9));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "lang-cpp")]
    #[tokio::test]
    async fn a_local_beats_a_member_of_the_same_name() {
        let (mut app, dir, mut fake, i) = inline_paused_cpp("inline-this-shadow").await;
        read_inline_cpp(&mut app, &mut fake).await;
        answer_this(&mut app, &mut fake, json!([{"name": "n", "value": "99", "variablesReference": 0}])).await;
        let first = label_at(&app, i, 5);
        assert!(first.contains("n = 1") && !first.contains("99"), "`int add(int n) {{`: {first}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "lang-cpp")]
    #[tokio::test]
    async fn members_clear_on_resume_and_are_asked_again() {
        let (mut app, dir, mut fake, i) = inline_paused_cpp("inline-this-again").await;
        read_inline_cpp(&mut app, &mut fake).await;
        answer_this(&mut app, &mut fake, json!([{"name": "total", "value": "1", "variablesReference": 0}])).await;
        assert!(label_at(&app, i, 6).contains("total = 1"));
        let q = app.editor.buffers[i].path.clone().unwrap();
        app.focus.set(PanelId::Editor);
        press(&mut app, F8);
        step_stop(&mut app, &mut fake, &q, 10).await;
        assert!(values(&app, i).is_empty(), "nothing before the new stop's answers");
        read_inline_cpp(&mut app, &mut fake).await;
        answer_this(&mut app, &mut fake, json!([{"name": "total", "value": "3", "variablesReference": 0}])).await;
        assert!(label_at(&app, i, 6).contains("total = 3"), "{}", label_at(&app, i, 6));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "lang-cpp")]
    #[tokio::test]
    async fn inline_member_expressions_are_evaluated() {
        let (mut app, dir, mut fake, i) = inline_paused_cpp("inline-eval").await;
        let toasts = texts(&app);
        let lines = console(&app);
        // The expressions need no frame variable, so they go out with `scopes`, in the order of the line.
        app.debug_sync_vars();
        let scopes = fake.recv("scopes").await;
        let mut asked = Vec::new();
        let mut reqs = Vec::new();
        for _ in 0..3 {
            let req = fake.recv("evaluate").await;
            asked.push((req["arguments"]["expression"].as_str().unwrap().to_string(), req["arguments"]["context"].clone()));
            reqs.push(req);
        }
        let want: Vec<(String, Value)> = ["p.x", "origin.y", "this->total"].iter().map(|e| (e.to_string(), json!("hover"))).collect();
        assert_eq!(asked, want);
        fake.respond(&reqs[0], json!({"result": "1", "variablesReference": 0}));
        fake.respond_error(&reqs[2], "No symbol \"total\" in current context.");
        fake.respond(&reqs[1], json!({"result": "4", "variablesReference": 0}));
        fake.respond(&scopes, gdb_scopes());
        pump_until(&mut app, |a| a.debug_panel.var_count() >= 3).await;
        answer_scopes(&mut fake, cpp_children).await;
        pump_until(&mut app, |a| a.debug_panel.auto_loaded() == 4).await;
        let this = fake.recv("evaluate").await;
        assert_eq!(this["arguments"], json!({"expression": "*this", "frameId": 0, "context": "hover"}));
        fake.respond(&this, json!({"result": "", "variablesReference": 9}));
        pump_until(&mut app, |a| a.debug.inline_extra.revision >= 4 || console(a) != lines).await;
        assert_eq!(console(&app), lines, "nothing in the Console");
        let req = fake.recv("variables").await;
        fake.respond(&req, json!({"variables": []}));
        pump_until(&mut app, |a| label_at(a, i, 9).contains("origin.y = 4")).await;
        let label = label_at(&app, i, 9);
        assert_eq!(
            label, "before = 0, p.x = 1, p = {…}, origin.y = 4, this = 0x1000",
            "`this` is a frame variable, written in `this->total`"
        );
        assert!(!label.contains("this->total"), "a failed expression shows nothing");
        assert_eq!(texts(&app), toasts, "no toast");
        assert_eq!(console(&app), lines, "still nothing in the Console");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "lang-cpp")]
    #[tokio::test]
    async fn the_eval_cap_holds() {
        let (mut app, dir) = test_app("inline-cap");
        let mut fakes = with_fake_adapters(&mut app, caps(), Order::LaunchEarly);
        app.config.debug.inline_values = true;
        write_run_toml(&app, DEMO);
        let fields: Vec<String> = (0..20).map(|n| format!("s.f{n}")).collect();
        let src = format!("struct S {{ int f0; }};\nint g(S s) {{\n    int a = {};\n    return a;\n}}\n", fields.join(" + "));
        let q = load(&mut app, "c.cpp", &src);
        let (mut fake, _) = running(&mut app, &mut fakes).await;
        stop_listed(&mut app, &mut fake, 7, vec![frame_at(0, "g", &q, 4)], json!([{"id": 7, "name": "t"}])).await;
        pump_until(&mut app, |a| point(a).is_some()).await;
        app.layout.hide(ToolWindowId::Debug);
        app.debug_sync_vars();
        app.debug_sync_vars();
        for _ in 0..16 {
            fake.recv("evaluate").await;
        }
        app.debug_sync_vars();
        let seen = sent_since(&mut fake).await;
        assert!(!seen.iter().any(|c| c == "evaluate"), "no more in this seq: {seen:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "lang-cpp")]
    #[tokio::test]
    async fn an_old_seq_eval_answer_is_dropped() {
        let (mut app, dir, mut fake, i) = inline_paused_cpp("inline-eval-old").await;
        read_inline_cpp(&mut app, &mut fake).await;
        let current = app.debug_panel.selection_seq();
        assert!(current > 0, "a stop has bumped the seq");
        let before = label_at(&app, i, 9);
        let epoch = epoch_of(&app);
        let kind = TagKind::InlineEval { seq: current - 1, expression: "p.x".into() };
        inject(&mut app, DapBody::Response { tag: DapTag { epoch, kind }, result: Ok(json!({"result": "77", "variablesReference": 0})) });
        assert_eq!(label_at(&app, i, 9), before, "the old answer shows nothing");
        assert!(!app.debug.inline_extra.evals.iter().any(|(_, v)| v.as_deref() == Some("77")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn no_this_no_ask() {
        let (mut app, dir, mut fake, _) = inline_paused("inline-no-this").await;
        read_inline(&mut app, &mut fake, inline_children).await;
        app.debug_sync_vars();
        let seen = sent_since(&mut fake).await;
        assert!(!seen.iter().any(|c| c == "evaluate"), "no `this` in a Rust frame: {seen:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A frame that is not C or C++ never asks `*this`, even when a variable is named `this`.
    #[tokio::test]
    async fn a_rust_frame_with_a_this_variable_asks_nothing() {
        fn with_this(reference: i64) -> Value {
            match reference {
                1 => json!({"variables": [
                    {"name": "this", "value": "0x1000", "type": "Acc *", "variablesReference": 0},
                    {"name": "a", "value": "1", "type": "int", "variablesReference": 0}]}),
                2 => json!({"variables": [{"name": "sum", "value": "3", "type": "int", "variablesReference": 0}]}),
                _ => json!({"variables": []}),
            }
        }
        let (mut app, dir, mut fake, _) = inline_paused("inline-rust-this").await;
        read_inline(&mut app, &mut fake, with_this).await;
        assert!(app.debug_panel.top_values().iter().any(|v| v.name == "this"), "the frame holds a `this`");
        app.debug_sync_vars();
        let seen = sent_since(&mut fake).await;
        assert!(!seen.iter().any(|c| c == "evaluate"), "no `*this` outside C and C++: {seen:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "lang-cpp")]
    #[tokio::test]
    async fn a_failed_this_evaluate_shows_nothing_and_stays_quiet() {
        let (mut app, dir, mut fake, i) = inline_paused_cpp("inline-this-error").await;
        let toasts = texts(&app);
        let lines = console(&app);
        read_inline_cpp(&mut app, &mut fake).await;
        let req = fake.recv("evaluate").await;
        fake.respond_error(&req, "Attempt to take contents of a non-pointer value.");
        pump_until(&mut app, |a| a.debug.inline_extra.revision >= 1).await;
        assert!(matches!(app.debug.inline_extra.members, Members::Failed), "the answer marks the members failed");
        assert!(!label_at(&app, i, 6).contains("total"), "{}", label_at(&app, i, 6));
        assert_eq!(texts(&app), toasts, "no toast");
        assert_eq!(console(&app), lines, "nothing in the Console");
        let seen = sent_since(&mut fake).await;
        assert!(!seen.iter().any(|c| c == "variables"), "no members asked: {seen:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "lang-cpp")]
    #[tokio::test]
    async fn a_this_evaluate_without_a_reference_shows_nothing_and_stays_quiet() {
        let (mut app, dir, mut fake, i) = inline_paused_cpp("inline-this-flat").await;
        let toasts = texts(&app);
        let lines = console(&app);
        read_inline_cpp(&mut app, &mut fake).await;
        let req = fake.recv("evaluate").await;
        fake.respond(&req, json!({"result": "{...}", "variablesReference": 0}));
        pump_until(&mut app, |a| a.debug.inline_extra.revision >= 1).await;
        assert!(matches!(app.debug.inline_extra.members, Members::Failed), "the answer marks the members failed");
        assert!(!label_at(&app, i, 6).contains("total"), "{}", label_at(&app, i, 6));
        assert_eq!(texts(&app), toasts, "no toast");
        assert_eq!(console(&app), lines, "nothing in the Console");
        let seen = sent_since(&mut fake).await;
        assert!(!seen.iter().any(|c| c == "variables"), "no members asked: {seen:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn inline_values_off_clear_and_stop_asking() {
        let (mut app, dir, mut fake, i) = inline_paused("inline-off").await;
        read_inline(&mut app, &mut fake, inline_children).await;
        let mut off = app.config.clone();
        off.debug.inline_values = false;
        app.apply_config(off);
        assert!(values(&app, i).is_empty(), "turned off");
        let m = app.editor.buffers[i].path.clone().unwrap();
        app.focus.set(PanelId::Editor);
        press(&mut app, F8);
        let mut seen = step_stop(&mut app, &mut fake, &m, 3).await;
        app.debug_sync_vars();
        seen.extend(sent_since(&mut fake).await);
        assert!(seen.iter().all(|c| c != "scopes"), "nothing is asked while hidden: {seen:?}");
        assert!(values(&app, i).is_empty());
        let mut on = app.config.clone();
        on.debug.inline_values = true;
        app.apply_config(on);
        assert_eq!(fake.recv("scopes").await["arguments"], json!({"frameId": 0}), "turned on: asked at once");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_scope_the_user_shut_still_gives_values() {
        let (mut app, dir, mut fake, i) = inline_paused("inline-shut").await;
        read_inline(&mut app, &mut fake, inline_children).await;
        app.layout.show(ToolWindowId::Debug);
        in_vars(&mut app);
        for _ in 0..4 {
            press(&mut app, KeyCode::Down);
        }
        press(&mut app, KeyCode::Left);
        let rows = var_rows(&mut app);
        assert!(rows.iter().any(|r| r.contains("▸ Locals")), "Locals is shut: {rows:?}");
        app.layout.hide(ToolWindowId::Debug);
        app.focus.set(PanelId::Editor);
        let m = app.editor.buffers[i].path.clone().unwrap();
        press(&mut app, F8);
        step_stop(&mut app, &mut fake, &m, 3).await;
        // The new stop reopens by name: Locals stays shut, yet its variables are read for the editor.
        read_inline(&mut app, &mut fake, inline_children).await;
        assert_eq!(values(&app, i), pairs(&[(0, "a = 1, b = 2"), (1, "sum = 3, a = 1, b = 2"), (2, "sum = 3")]));
        let rows = var_rows(&mut app);
        assert!(rows.iter().any(|r| r.contains("▸ Locals")), "and it is still shut: {rows:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_frame_without_a_file_asks_nothing_while_hidden() {
        let (mut app, dir) = test_app("inline-nofile");
        let mut fakes = with_fake_adapters(&mut app, caps(), Order::LaunchEarly);
        app.config.debug.inline_values = true;
        write_run_toml(&app, DEMO);
        let (mut fake, _) = running(&mut app, &mut fakes).await;
        let frames = vec![json!({"id": 0, "name": "start", "line": 0, "column": 0})];
        stop_listed(&mut app, &mut fake, 7, frames, json!([{"id": 7, "name": "t"}])).await;
        assert!(app.debug_panel.selected_frame().is_some_and(|f| f.location.is_none()));
        app.layout.hide(ToolWindowId::Debug);
        app.debug_sync_vars();
        let sent = sent_since(&mut fake).await;
        assert!(sent.iter().all(|c| c != "scopes"), "{sent:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- instruction stepping and the Disassembly tab (yman 464) ----

    fn disasm_caps() -> Value {
        let mut c = caps();
        c["supportsSteppingGranularity"] = json!(true);
        c["supportsDisassembleRequest"] = json!(true);
        c
    }

    fn frame_ip(id: i64, name: &str, path: &Path, line: i64, ip: &str) -> Value {
        let mut f = frame_at(id, name, path, line);
        f["instructionPointerReference"] = json!(ip);
        f
    }

    fn setup_with(name: &str, caps: Value) -> (App, PathBuf, UnboundedReceiver<FakeAdapter>) {
        let (mut app, dir) = test_app(name);
        let fakes = with_fake_adapters(&mut app, caps, Order::LaunchEarly);
        write_run_toml(&app, DEMO);
        (app, dir, fakes)
    }

    /// A stop on thread 7 whose only frame is `main` at `path`:`line` with pc `ip`, handled up to the frame's pc.
    async fn stop_ip(app: &mut App, fake: &mut FakeAdapter, path: &Path, line: i64, ip: &str) {
        let frames = vec![frame_ip(0, "main", path, line, ip)];
        stop_frames(app, fake, 7, frames, json!([{"id": 7, "name": "t"}])).await;
        let ip = ip.to_string();
        pump_until(app, |a| a.debug_panel.selected_frame().and_then(|f| f.pc.clone()) == Some(ip.clone())).await;
    }

    /// A running session stopped at `path`:`line`, pc `ip`; the Debug window shows its Disassembly tab.
    async fn paused_disasm(app: &mut App, fakes: &mut UnboundedReceiver<FakeAdapter>, path: &Path, line: i64, ip: &str) -> FakeAdapter {
        let (mut fake, _) = running(app, fakes).await;
        stop_ip(app, &mut fake, path, line, ip).await;
        app.debug_panel.set_tab(DebugTab::Disassembly);
        fake
    }

    fn instr(address: &str, text: &str) -> Value {
        json!({"address": address, "instruction": text, "instructionBytes": "90"})
    }

    /// `n` instructions from `first`, 4 bytes apart.
    fn listing_from(first: u64, n: usize) -> Value {
        json!({"instructions": (0..n).map(|i| instr(&format!("{:#x}", first + 4 * i as u64), "nop")).collect::<Vec<_>>()})
    }

    /// Performs a step, takes its request (`command`), answers it and waits for the app to see the program run.
    async fn step_sent(app: &mut App, fake: &mut FakeAdapter, action: DebugAction, command: &str) -> Value {
        let before = epoch_of(app);
        app.perform(Action::Debug(action));
        let req = fake.recv(command).await;
        fake.respond(&req, json!({}));
        dap_until(app, |x| epoch_of(x) > before).await;
        req
    }

    /// Ticks and takes the `disassemble` request.
    async fn asked_disassemble(app: &mut App, fake: &mut FakeAdapter) -> Value {
        app.on_tick();
        fake.recv("disassemble").await
    }

    async fn shown_disasm(app: &mut App) {
        pump_until(app, |a| a.debug_panel.disasm().load == crate::dap::disasm::DisasmLoad::Shown).await;
    }

    #[tokio::test]
    async fn instruction_keys_by_focus() {
        let (mut app, dir, mut fakes) = setup_with("instr-keys", disasm_caps());
        let a = six(&mut app);
        let _fake = paused(&mut app, &mut fakes, &a, 3).await;
        let dbg = |d| Some(Action::Debug(d));
        let over = key(KeyCode::F(7), KeyModifiers::CONTROL | KeyModifiers::SHIFT);
        let into = key(KeyCode::F(7), KeyModifiers::ALT | KeyModifiers::SHIFT);
        for panel in [PanelId::Editor, PanelId::Project, PanelId::Git, PanelId::Debug] {
            app.focus.set(panel);
            assert_eq!(action_of(&mut app, over), dbg(DebugAction::StepOverInstruction), "{panel:?}");
            assert_eq!(action_of(&mut app, into), dbg(DebugAction::StepIntoInstruction), "{panel:?}");
        }
        press(&mut app, F9);
        dap_until(&mut app, |x| x.debug.phase() == Some(Phase::Running)).await;
        app.focus.set(PanelId::Editor);
        assert_eq!(action_of(&mut app, over), None, "running");
        assert_eq!(action_of(&mut app, into), None, "running");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn instruction_steps_go_out_with_granularity() {
        let (mut app, dir, mut fakes) = setup_with("instr-wire", disasm_caps());
        let a = six(&mut app);
        let mut fake = paused(&mut app, &mut fakes, &a, 3).await;
        let req = step_sent(&mut app, &mut fake, DebugAction::StepOverInstruction, "next").await;
        assert_eq!(req["arguments"], json!({"threadId": 7, "granularity": "instruction"}));
        stop_at(&mut app, &mut fake, 7, &a, 3).await;
        let req = step_sent(&mut app, &mut fake, DebugAction::StepIntoInstruction, "stepIn").await;
        assert_eq!(req["arguments"], json!({"threadId": 7, "granularity": "instruction"}));
        stop_at(&mut app, &mut fake, 7, &a, 3).await;
        assert!(!app.debug.session.as_ref().unwrap().instruction_wanted, "a stop ends the asked instruction step");
        let req = step_sent(&mut app, &mut fake, DebugAction::StepOver, "next").await;
        assert_eq!(req["arguments"], json!({"threadId": 7}));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn instruction_step_without_the_capability_toasts() {
        let (mut app, dir, mut fakes) = setup("instr-refused", Order::LaunchEarly);
        let a = six(&mut app);
        let mut fake = paused(&mut app, &mut fakes, &a, 3).await;
        app.perform(Action::Debug(DebugAction::StepOverInstruction));
        pump_until(&mut app, |x| texts(x).iter().any(|t| t.contains("cannot step by instruction"))).await;
        assert_eq!(last(&app), (Level::Info, "The debug adapter cannot step by instruction".to_string()));
        assert_eq!(app.debug.phase(), Some(Phase::Suspended));
        assert!(!app.debug.session.as_ref().unwrap().instruction_step, "a refused step leaves the flag clear");
        // The very next message is the new file's breakpoints: no `next` went out.
        assert_quiet(&mut app, &mut fake, "q-instr.log").await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn disassembly_is_asked_only_on_its_shown_tab() {
        let (mut app, dir, mut fakes) = setup_with("disasm-lazy", disasm_caps());
        let a = six(&mut app);
        let mut fake = paused_disasm(&mut app, &mut fakes, &a, 3, "0x1000").await;
        app.debug_panel.set_tab(DebugTab::Console);
        quiet_twice(&mut app, &mut fake, "dq-console.log").await;
        app.debug_panel.set_tab(DebugTab::Disassembly);
        app.layout.hide(ToolWindowId::Debug);
        quiet_twice(&mut app, &mut fake, "dq-hidden.log").await;
        app.layout.show(ToolWindowId::Debug);
        let req = asked_disassemble(&mut app, &mut fake).await;
        assert_eq!(
            req["arguments"],
            json!({"memoryReference": "0x1000", "instructionOffset": 0, "instructionCount": 32, "resolveSymbols": true})
        );
        quiet_twice(&mut app, &mut fake, "dq-again.log").await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn disassembly_shows_and_marks_the_pc() {
        let (mut app, dir, mut fakes) = setup_with("disasm-show", disasm_caps());
        let a = six(&mut app);
        let mut fake = paused_disasm(&mut app, &mut fakes, &a, 3, "0x555555555139").await;
        let req = asked_disassemble(&mut app, &mut fake).await;
        let add = json!({"address": "0x555555555139", "instruction": "push   %rbp", "instructionBytes": "55", "symbol": "add",
            "line": 3, "location": {"name": "demo.c", "path": "demo.c", "sourceReference": 1}});
        let mov = json!({"address": "0x55555555513a", "instruction": "mov\t%rsp,%rbp", "instructionBytes": "48 89 e5", "line": 3,
            "location": {"name": "demo.c", "path": "demo.c", "sourceReference": 1}});
        let next = json!({"address": "0x55555555513d", "instruction": "mov    %edi,-0x14(%rbp)", "line": 4,
            "location": {"name": "demo.c", "path": "demo.c", "sourceReference": 1}});
        fake.respond(&req, json!({"instructions": [add, mov, next]}));
        shown_disasm(&mut app).await;
        let view = app.debug_panel.disasm();
        assert_eq!(view.pc_row, Some(0));
        assert_eq!(view.list.selected, 0);
        let row = |i: usize| (view.rows[i].symbol.clone(), view.rows[i].place.clone(), view.rows[i].instruction.clone());
        assert_eq!(row(0), (Some("add".into()), Some("demo.c:3".into()), "push   %rbp".into()));
        assert_eq!(row(1), (None, None, "mov %rsp,%rbp".into()), "no place while the line stays; a tab is a space");
        assert_eq!(row(2).1, Some("demo.c:4".into()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn the_listing_keeps_its_start_while_stepping() {
        let (mut app, dir, mut fakes) = setup_with("disasm-anchor", disasm_caps());
        let a = six(&mut app);
        let mut fake = paused_disasm(&mut app, &mut fakes, &a, 3, "0x1000").await;
        let req = asked_disassemble(&mut app, &mut fake).await;
        assert_eq!(req["arguments"]["memoryReference"], "0x1000");
        fake.respond(&req, listing_from(0x1000, 32));
        shown_disasm(&mut app).await;
        assert_eq!(app.debug_panel.disasm().pc_row, Some(0));
        step_sent(&mut app, &mut fake, DebugAction::StepOverInstruction, "next").await;
        stop_ip(&mut app, &mut fake, &a, 3, "0x1004").await;
        let req = asked_disassemble(&mut app, &mut fake).await;
        assert_eq!(req["arguments"]["memoryReference"], "0x1000", "the anchor stays while the pc is above the tail");
        fake.respond(&req, listing_from(0x1000, 32));
        shown_disasm(&mut app).await;
        assert_eq!(app.debug_panel.disasm().pc_row, Some(1));
        step_sent(&mut app, &mut fake, DebugAction::StepOverInstruction, "next").await;
        // Row 24 of 32: 24 + 8 is not below 32.
        stop_ip(&mut app, &mut fake, &a, 3, "0x1060").await;
        let req = asked_disassemble(&mut app, &mut fake).await;
        assert_eq!(req["arguments"]["memoryReference"], "0x1060");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_disassembly_answer_of_an_older_choice_is_dropped() {
        let (mut app, dir, mut fakes) = setup_with("disasm-stale", disasm_caps());
        let a = six(&mut app);
        let (mut fake, _) = running(&mut app, &mut fakes).await;
        let frames = vec![frame_ip(0, "add", &a, 3, "0x1000"), frame_ip(1, "main", &a, 5, "0x2000")];
        stop_listed(&mut app, &mut fake, 7, frames, json!([{"id": 7, "name": "t"}])).await;
        app.debug_panel.set_tab(DebugTab::Disassembly);
        let old = asked_disassemble(&mut app, &mut fake).await;
        assert_eq!(old["arguments"]["memoryReference"], "0x1000");
        // Choose the other frame, then look at the Disassembly tab again: the new listing is asked.
        in_frames(&mut app);
        app.perform(Action::Debug(DebugAction::Down));
        assert_eq!(app.debug_panel.selected_frame().unwrap().id, 1);
        app.debug_panel.set_tab(DebugTab::Disassembly);
        let new = asked_disassemble(&mut app, &mut fake).await;
        assert_eq!(new["arguments"]["memoryReference"], "0x2000");
        fake.respond(&old, listing_from(0x1000, 4));
        handle_next(&mut app, |m| matches!(m, AppMsg::Dap(_))).await;
        let view = app.debug_panel.disasm();
        assert_eq!((view.load.clone(), view.rows.len()), (crate::dap::disasm::DisasmLoad::Asked, 0), "the old answer applied nowhere");
        fake.respond(&new, listing_from(0x2000, 4));
        shown_disasm(&mut app).await;
        assert_eq!(app.debug_panel.disasm().rows[0].address, "0x2000");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_failed_disassembly_stays_in_the_tab() {
        let (mut app, dir, mut fakes) = setup_with("disasm-failed", disasm_caps());
        let a = six(&mut app);
        let mut fake = paused_disasm(&mut app, &mut fakes, &a, 3, "0x0").await;
        let toasts = app.notifications.len();
        let req = asked_disassemble(&mut app, &mut fake).await;
        fake.respond_error(&req, "Cannot access memory at address 0x0");
        let failed = crate::dap::disasm::DisasmLoad::Failed("Cannot access memory at address 0x0".into());
        pump_until(&mut app, |x| x.debug_panel.disasm().load == failed).await;
        assert_eq!(app.notifications.len(), toasts, "no toast");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn no_disassemble_capability_asks_nothing() {
        let (mut app, dir, mut fakes) = setup("disasm-no-cap", Order::LaunchEarly);
        let a = six(&mut app);
        let mut fake = paused_disasm(&mut app, &mut fakes, &a, 3, "0x1000").await;
        quiet_twice(&mut app, &mut fake, "nc.log").await;
        assert!(drawn(&mut app).contains("The adapter cannot disassemble"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn an_instruction_step_into_no_source_shows_the_top_frame() {
        let (mut app, dir, mut fakes) = setup_with("disasm-plt", disasm_caps());
        let a = six(&mut app);
        let mut fake = paused_disasm(&mut app, &mut fakes, &a, 3, "0x1000").await;
        let plt = || {
            vec![
                json!({"id": 0, "name": "printf@plt", "line": 0, "instructionPointerReference": "0x2000"}),
                frame_ip(1, "main", &a, 3, "0x1004"),
            ]
        };
        let toast = "Paused in printf@plt, no source";
        let stack_in = |x: &App| x.debug_panel.frame(1).is_some();
        step_sent(&mut app, &mut fake, DebugAction::StepIntoInstruction, "stepIn").await;
        stop_frames(&mut app, &mut fake, 7, plt(), json!([{"id": 7, "name": "t"}])).await;
        pump_until(&mut app, stack_in).await;
        assert_eq!(app.debug_panel.selected_frame().unwrap().name, "printf@plt");
        assert_eq!(app.debug_panel.selected_frame().unwrap().id, 0);
        assert_eq!(point(&app), None);
        assert!(!texts(&app).iter().any(|t| t == toast), "the Disassembly tab shows where the pc is: {:?}", texts(&app));
        // The same stop with another tab shown says it.
        app.debug_panel.set_tab(DebugTab::Console);
        step_sent(&mut app, &mut fake, DebugAction::StepIntoInstruction, "stepIn").await;
        stop_frames(&mut app, &mut fake, 7, plt(), json!([{"id": 7, "name": "t"}])).await;
        pump_until(&mut app, stack_in).await;
        assert!(texts(&app).iter().any(|t| t == toast), "{:?}", texts(&app));
        // A line step keeps the first frame with a source.
        let step = step_sent(&mut app, &mut fake, DebugAction::StepInto, "stepIn").await;
        assert_eq!(step["arguments"], json!({"threadId": 7}));
        stop_frames(&mut app, &mut fake, 7, plt(), json!([{"id": 7, "name": "t"}])).await;
        pump_until(&mut app, |x| point(x).is_some()).await;
        assert_eq!(app.debug_panel.selected_frame().unwrap().id, 1);
        assert_eq!(point(&app), Some((a.clone(), 2)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn show_disassembly_shows_and_focuses_the_tab() {
        let (mut app, dir) = test_app("disasm-show-window");
        app.layout.hide(ToolWindowId::Debug);
        app.focus.set(PanelId::Editor);
        app.perform(Action::Debug(DebugAction::ShowDisassembly));
        assert!(app.layout.is_visible(ToolWindowId::Debug));
        assert!(app.focus.is(PanelId::Debug));
        assert_eq!(app.debug_panel.tab(), DebugTab::Disassembly);
        // Shown already: it only takes focus.
        app.focus.set(PanelId::Editor);
        app.debug_panel.set_tab(DebugTab::Console);
        app.perform(Action::Debug(DebugAction::ShowDisassembly));
        assert!(app.focus.is(PanelId::Debug));
        assert_eq!(app.debug_panel.tab(), DebugTab::Disassembly);
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- the session tree (yman 437) ----

    /// The root's `listen` as a resolved address, for Fake adapters that have none.
    pub(crate) fn fake_listen(app: &mut App) {
        let addr: ListenAddr = Arc::new(std::sync::OnceLock::from(DialAddr::Tcp("127.0.0.1:9".into())));
        app.debug.session.as_mut().unwrap().listen = Some(addr);
    }

    /// Each fake answers a stop as `cooperate` does, then waits for the client to close; resolves when all have.
    fn cooperate_all(fakes: Vec<FakeAdapter>) -> JoinHandle<()> {
        let tasks: Vec<JoinHandle<()>> = fakes
            .into_iter()
            .map(|mut f| {
                tokio::spawn(async move {
                    cooperate(&mut f).await;
                    f.closed().await;
                })
            })
            .collect();
        tokio::spawn(async move {
            for t in tasks {
                t.await.expect("a fake cooperated");
            }
        })
    }

    /// (id, depth, name, selected) of every row.
    fn tree_rows(app: &App) -> Vec<(u64, usize, String, bool)> {
        app.debug.tree().into_iter().map(|r| (r.id.0, r.depth, r.name, r.selected)).collect()
    }

    fn selected_id(app: &App) -> u64 {
        app.debug.session.as_ref().unwrap().id.0
    }

    /// `parent` asks for a launch child with `configuration`; returns the child's adapter once the App has added it.
    pub(crate) async fn child_of(
        app: &mut App,
        fakes: &mut UnboundedReceiver<FakeAdapter>,
        parent: &FakeAdapter,
        configuration: Value,
    ) -> FakeAdapter {
        let want = app.debug.tree().len() + 1;
        parent.request("startDebugging", json!({"request": "launch", "configuration": configuration}));
        within("the child is in the tree", dap_until(app, |a| a.debug.tree().len() == want)).await;
        within("the child's adapter", fakes.recv()).await.expect("a child adapter")
    }

    async fn accepted(listener: &tokio::net::TcpListener) -> tokio::net::TcpStream {
        within("accept", listener.accept()).await.expect("an accepted connection").0
    }

    #[test]
    fn session_tree_child_address_rule() {
        let listen: ListenAddr = Arc::new(std::sync::OnceLock::from(DialAddr::Tcp("10.0.0.1:1".into())));
        let unresolved: ListenAddr = ListenAddr::default();
        let tcp = |s: &str| Some(DialAddr::Tcp(s.into()));
        let connect = |host: Value, port: Value| json!({"connect": {"host": host, "port": port}});
        assert_eq!(child_address(&connect(json!("127.0.0.1"), json!(5678)), Some(&listen)), tcp("127.0.0.1:5678"));
        assert_eq!(child_address(&connect(json!("::1"), json!(1)), Some(&listen)), tcp("[::1]:1"));
        assert_eq!(child_address(&connect(json!("h"), json!(65535)), None), tcp("h:65535"));
        for bad in [
            connect(json!("127.0.0.1"), json!(0)),
            connect(json!("127.0.0.1"), json!(70000)),
            connect(json!("127.0.0.1"), json!("x")),
            connect(json!(""), json!(5678)),
            connect(json!(7), json!(5678)),
            json!({"connect": "x"}),
            json!({"connect": {"host": "127.0.0.1"}}),
            json!({}),
            Value::Null,
        ] {
            assert_eq!(child_address(&bad, Some(&listen)), tcp("10.0.0.1:1"), "{bad}");
            assert_eq!(child_address(&bad, Some(&unresolved)), None, "{bad}");
            assert_eq!(child_address(&bad, None), None, "{bad}");
        }
    }

    /// Stops the tree, with `done` answering the adapters' stops, and checks that the root's group is gone.
    async fn end_tree(app: &mut App, done: JoinHandle<()>, pid: u32) {
        let retiring = app.debug.retire().expect("a tree to retire");
        within("the retire", retiring).await.expect("the retire task");
        within("the fakes", done).await.expect("the fakes task");
        assert!(group_gone(pid).await, "the adapter's group is still there");
    }

    #[tokio::test]
    async fn session_tree_a_listen_root_dials_its_children_at_its_address() {
        let (mut app, dir) = test_app("tree-listen");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let script = "echo \"Debug server listening at 127.0.0.1:$1\"; exec sleep 30";
        let command = ["sh", "-c", script, "sh", listener.local_addr().unwrap().port().to_string().as_str()].map(String::from).to_vec();
        listen_adapter(&mut app, command, None);
        shift_f9(&mut app);
        handle_next(&mut app, |m| matches!(m, AppMsg::DebugReady { .. })).await;
        let (pid, root_id) = {
            let l = app.debug.session.as_ref().unwrap();
            (l.client.pid().expect("a process group"), l.id.0)
        };
        let mut root = fake::over_stream(accepted(&listener).await, caps(), Order::InitializedFirst);
        within("the root's start", async { while root.next().await["command"] != "configurationDone" {} }).await;
        within("root running", dap_until(&mut app, |a| a.debug.phase() == Some(Phase::Running))).await;

        let main = json!({"type": "pwa-node", "name": "main.js [1]", "__pendingTargetId": "a"});
        let seq = root.request("startDebugging", json!({"request": "launch", "configuration": main}));
        let answer = within("the answer", root.response_to(seq)).await;
        assert_eq!(answer["success"], json!(true));
        within("the child", dap_until(&mut app, |a| a.debug.tree().len() == 2)).await;
        let mut child = fake::over_stream(accepted(&listener).await, caps(), Order::InitializedFirst);
        let init = within("child initialize", child.recv("initialize")).await;
        assert_eq!(init["arguments"]["adapterID"], json!("lis"));
        assert_eq!(init["arguments"]["supportsStartDebuggingRequest"], json!(true));
        assert_eq!(within("child launch", child.recv("launch")).await["arguments"], main);
        within("the child's start", child.recv("configurationDone")).await;
        assert_eq!(selected_id(&app), root_id + 1);
        assert_eq!(app.debug.session.as_ref().unwrap().parent, Some(SessionId(root_id)));

        let sub = json!({"type": "pwa-node", "name": "child.js [2]"});
        child.request("startDebugging", json!({"request": "launch", "configuration": sub}));
        within("the grandchild", dap_until(&mut app, |a| a.debug.tree().len() == 3)).await;
        let mut grandchild = fake::over_stream(accepted(&listener).await, caps(), Order::InitializedFirst);
        assert_eq!(within("grandchild launch", grandchild.recv("launch")).await["arguments"], sub);
        within("the grandchild's start", grandchild.recv("configurationDone")).await;
        assert_eq!(selected_id(&app), root_id + 2);
        let name = |s: &str| s.to_string();
        assert_eq!(
            tree_rows(&app),
            vec![
                (root_id, 0, name("demo"), false),
                (root_id + 1, 1, name("main.js [1]"), false),
                (root_id + 2, 2, name("child.js [2]"), true),
            ]
        );
        end_tree(&mut app, cooperate_all(vec![grandchild, child, root]), pid).await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn session_tree_a_connect_child_dials_its_own_address() {
        let (mut app, dir) = test_app("tree-connect");
        let path = dir.join("l.sock");
        let root_listener = tokio::net::UnixListener::bind(&path).unwrap();
        let script = "echo \"Listening for: unix-connect://$1\" >&2; exec sleep 30";
        let command = ["sh", "-c", script, "sh", path.to_str().unwrap()].map(String::from).to_vec();
        listen_adapter(&mut app, command, None);
        shift_f9(&mut app);
        handle_next(&mut app, |m| matches!(m, AppMsg::DebugReady { .. })).await;
        let pid = app.debug.session.as_ref().unwrap().client.pid().expect("a process group");
        let (stream, _) = within("the root's accept", root_listener.accept()).await.unwrap();
        let mut root = fake::over_stream(stream, caps(), Order::InitializedFirst);
        within("the root's start", async { while root.next().await["command"] != "configurationDone" {} }).await;
        within("root running", dap_until(&mut app, |a| a.debug.phase() == Some(Phase::Running))).await;

        let own = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = own.local_addr().unwrap().port();
        let configuration = json!({"name": "Subprocess 7", "connect": {"host": "127.0.0.1", "port": port}});
        root.request("startDebugging", json!({"request": "attach", "configuration": configuration}));
        within("the child", dap_until(&mut app, |a| a.debug.tree().len() == 2)).await;
        let mut child = fake::over_stream(accepted(&own).await, caps(), Order::InitializedFirst);
        assert!(tokio::time::timeout(Duration::from_millis(300), root_listener.accept()).await.is_err(), "the root's address was dialed");
        assert_eq!(tree_rows(&app)[1].2, "Subprocess 7");
        assert_eq!(app.debug.session.as_ref().unwrap().request, StartRequest::Attach);
        assert_eq!(within("child attach", child.recv("attach")).await["arguments"], configuration);
        within("the child's start", child.recv("configurationDone")).await;
        // An attach is detached: its adapter gets `disconnect` and no `terminate`.
        let detached = tokio::spawn(async move {
            let disconnect = child.recv("disconnect").await;
            child.respond(&disconnect, Value::Null);
            child.closed().await;
        });
        let rooted = cooperate_all(vec![root]);
        let done = tokio::spawn(async move {
            detached.await.expect("the attach child");
            rooted.await.expect("the root");
        });
        end_tree(&mut app, done, pid).await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn session_tree_a_child_with_no_address_is_refused() {
        let (mut app, dir, mut fakes, root) = live("tree-no-address", Order::LaunchDeferred).await;
        root.request("startDebugging", json!({"request": "launch", "configuration": {"name": "x"}}));
        let text = "Debug adapter 'fake' asked for a child session, but jetl does not reach it over a socket";
        within("the toast", dap_until(&mut app, |a| texts(a).iter().any(|t| t == text))).await;
        assert_eq!(last(&app), (Level::Error, text.to_string()));
        assert!(tokio::time::timeout(Duration::from_millis(300), fakes.recv()).await.is_err(), "an adapter was connected");
        assert_eq!(tree_rows(&app).len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn session_tree_a_child_takes_the_marks_and_the_console() {
        let (mut app, dir, mut fakes, root) = live("tree-marks", Order::LaunchDeferred).await;
        fake_listen(&mut app);
        let a = six(&mut app);
        toggle(&mut app, &a, 2);
        let mut child = child_of(&mut app, &mut fakes, &root, json!({"type": "x"})).await;
        let set = within("the child's breakpoints", child.recv("setBreakpoints")).await;
        assert_eq!(lines(&set), vec![3]);
        assert_eq!(source(&set), a.to_string_lossy());
        let id = selected_id(&app);
        assert_eq!(tree_rows(&app)[1].2, format!("Session {id}"));
        output(&child, "stdout", "hello\n");
        within("the child's output", console_until(&mut app, |x| console(x).contains(&"hello".to_string()))).await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A root stopped at line 3 of the six-line source, then a child asked for: (app, dir, fakes, root, child, source).
    async fn stopped_root_with_a_child(name: &str) -> (App, PathBuf, UnboundedReceiver<FakeAdapter>, FakeAdapter, FakeAdapter, PathBuf) {
        let (mut app, dir, mut fakes, mut root) = live(name, Order::LaunchDeferred).await;
        fake_listen(&mut app);
        let a = six(&mut app);
        within("the stop", stop_at(&mut app, &mut root, 7, &a, 3)).await;
        within("suspended", dap_until(&mut app, |x| x.debug.suspended())).await;
        let child = child_of(&mut app, &mut fakes, &root, json!({"name": "kid"})).await;
        (app, dir, fakes, root, child, a)
    }

    #[tokio::test]
    async fn session_line_counts_the_tree() {
        let (app, dir, _fakes, _root) = live("line-counts", Order::LaunchDeferred).await;
        assert_eq!(app.debug.session_line(), None);
        let _ = std::fs::remove_dir_all(&dir);
        let (mut app, dir, _fakes, _root, child, _a) = stopped_root_with_a_child("line-counts-2").await;
        assert_eq!(app.debug.session_line().as_deref(), Some(" Session: demo (1 of 2) ▾ "));
        let id = app.debug.tree()[1].id;
        app.debug_select_session(id);
        assert_eq!(app.debug.session_line().as_deref(), Some(" Session: kid (2 of 2) ▾ "));
        drop(child);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_child_session_name_is_one_clean_line() {
        let (mut app, dir, mut fakes, root, _child, _a) = stopped_root_with_a_child("child-name").await;
        let _kid = child_of(&mut app, &mut fakes, &root, json!({"name": "k\u{1b}[31mi\nd"})).await;
        let id = app.debug.tree()[2].id;
        app.debug_select_session(id);
        let line = app.debug.session_line().unwrap();
        assert!(!line.contains('\u{1b}') && !line.contains('\n'), "{line:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_parked_session_memory_reading_clears_its_asking() {
        let (mut app, dir, _fakes, _root, _child, _a) = stopped_root_with_a_child("parked-mem").await;
        let (root_id, child_id) = (tree_rows(&app)[0].0, tree_rows(&app)[1].0);
        app.debug.session.as_mut().unwrap().mem.asking = true;
        app.debug_select_session(SessionId(child_id));
        let generation = app.workspace.generation;
        app.debug_adapter_memory_read(generation, SessionId(root_id), Some(1));
        app.debug_select_session(SessionId(root_id));
        assert!(!app.debug.session.as_ref().unwrap().mem.asking, "the parked session's read stayed pending");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn showing_a_stop_again_does_not_toast_it() {
        let (mut app, dir, _fakes, mut root, _child, _a) = stopped_root_with_a_child("tree-select-quiet").await;
        let (root_id, child_id) = (tree_rows(&app)[0].0, tree_rows(&app)[1].0);
        app.layout.hide(ToolWindowId::Debug);
        app.debug_select_session(SessionId(child_id));
        app.debug_select_session(SessionId(root_id));
        within("the stack of the stop again", root.recv("stackTrace")).await;
        assert!(texts(&app).iter().all(|t| !t.starts_with("Paused (")), "{:?}", texts(&app));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn session_tree_a_suspended_selection_keeps_it() {
        let (app, dir, _fakes, _root, _child, a) = stopped_root_with_a_child("tree-suspended").await;
        let r = tree_rows(&app);
        assert_eq!(r.len(), 2);
        assert!(r[0].3 && !r[1].3, "{r:?}");
        assert_eq!(app.debug.parked.len(), 1);
        assert_eq!(point(&app), Some((a, 2)), "the stop is still shown");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn session_tree_select_swaps_and_shows_the_stop_again() {
        let (mut app, dir, _fakes, mut root, _child, _a) = stopped_root_with_a_child("tree-select").await;
        let (root_id, child_id) = (tree_rows(&app)[0].0, tree_rows(&app)[1].0);
        app.debug_select_session(SessionId(child_id));
        assert_eq!(selected_id(&app), child_id);
        assert_eq!(point(&app), None, "the child has no stop to show");
        let before = tree_rows(&app);
        app.debug_select_session(SessionId(child_id));
        app.debug_select_session(SessionId(999));
        assert_eq!(tree_rows(&app), before, "the selected and an unknown id change nothing");
        app.debug_select_session(SessionId(root_id));
        assert_eq!(selected_id(&app), root_id);
        let req = within("the stack of the stop again", root.recv("stackTrace")).await;
        assert_eq!(req["arguments"]["threadId"], json!(7));
        assert_eq!(app.debug.parked.len(), 1);
        assert!(app.debug.session.as_ref().unwrap().last_stop.is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn session_tree_a_parked_stop_takes_an_unanswered_run_to_carrier_away() {
        let (mut app, dir, _fakes, mut root, child, a) = stopped_root_with_a_child("tree-run-to-swap").await;
        let child_id = tree_rows(&app)[1].0;
        at_line(&mut app, 4);
        run_to_cursor(&mut app);
        let carrier = within("the carrier", root.recv("setBreakpoints")).await;
        assert_eq!(entries(&carrier), json!([{"line": 5}]));
        assert!(live_of(&app).run_to.is_some());
        child.event("stopped", json!({"reason": "breakpoint", "threadId": 1}));
        within("the child is selected", dap_until(&mut app, |x| selected_id(x) == child_id)).await;
        let restore = within("the root's restore", root.recv("setBreakpoints")).await;
        assert_eq!(entries(&restore), json!([]), "the carrier is gone from the root's source");
        assert_eq!(source(&restore), a.to_string_lossy());
        assert!(live_of(&app).run_to.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The adapter that has received `terminate` ends as `cooperate` does for the rest: `terminated`, `disconnect` answered.
    async fn finish_stop(fake: &mut FakeAdapter) {
        fake.event("terminated", Value::Null);
        let disconnect = within("disconnect", fake.recv("disconnect")).await;
        fake.respond(&disconnect, Value::Null);
    }

    /// `fake` gets no `terminate` in 300 ms.
    async fn no_terminate(fake: &mut FakeAdapter, what: &str) {
        assert!(tokio::time::timeout(Duration::from_millis(300), fake.recv("terminate")).await.is_err(), "{what} got a terminate");
    }

    /// The App handles messages for 300 ms.
    async fn pump_a_while(app: &mut App) {
        let _ = tokio::time::timeout(Duration::from_millis(300), dap_until(app, |_| false)).await;
    }

    type Three = (App, PathBuf, FakeAdapter, FakeAdapter, FakeAdapter, UnboundedReceiver<FakeAdapter>);

    /// A root, its child and its grandchild, all running, the grandchild selected: (app, dir, root, child, grandchild, fakes).
    async fn three_levels(name: &str) -> Three {
        let (mut app, dir, mut fakes, root) = live(name, Order::LaunchDeferred).await;
        fake_listen(&mut app);
        let child = child_of(&mut app, &mut fakes, &root, json!({"name": "main.js [1]"})).await;
        let grandchild = child_of(&mut app, &mut fakes, &child, json!({"name": "child.js [2]"})).await;
        within("every session started", dap_until(&mut app, |a| a.debug.tree().iter().all(|r| r.phase != Phase::Initializing))).await;
        (app, dir, root, child, grandchild, fakes)
    }

    /// The open menu's (label, enabled, action) rows.
    fn menu_rows(app: &App) -> Vec<(String, bool, Option<Action>)> {
        let menu = app.menu.as_ref().expect("a menu");
        menu.items.iter().map(|i| (i.label.clone(), i.enabled, i.action.clone())).collect()
    }

    fn select_session(id: u64) -> Option<Action> {
        Some(Action::Debug(DebugAction::SelectSession(id)))
    }

    #[tokio::test]
    async fn session_chooser_lists_the_tree_indented() {
        let (mut app, dir, _root, _child, _grandchild, _fakes) = three_levels("chooser-indent").await;
        let ids: Vec<u64> = tree_rows(&app).iter().map(|r| r.0).collect();
        in_frames(&mut app);
        app.debug_panel.set_tab(DebugTab::Console);
        press(&mut app, KeyCode::Char('s'));
        assert_eq!(
            menu_rows(&app),
            [
                ("demo".to_string(), true, select_session(ids[0])),
                ("  main.js [1]".to_string(), true, select_session(ids[1])),
                ("    child.js [2]".to_string(), false, select_session(ids[2])),
            ]
        );
        assert_eq!(app.debug_panel.tab(), DebugTab::Frames);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn session_chooser_marks_paused_sessions() {
        let (mut app, dir, _fakes, _root, _child, _a) = stopped_root_with_a_child("chooser-paused").await;
        let ids: Vec<u64> = tree_rows(&app).iter().map(|r| r.0).collect();
        app.perform(Action::Debug(DebugAction::ChooseSession));
        assert_eq!(
            menu_rows(&app),
            [("demo  paused".to_string(), false, select_session(ids[0])), ("  kid".to_string(), true, select_session(ids[1]))]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn session_chooser_refuses_without_a_tree() {
        let (mut app, dir) = test_app("chooser-none");
        app.perform(Action::Debug(DebugAction::ChooseSession));
        assert_eq!(last(&app), (Level::Info, "No debug session".to_string()));
        assert!(app.menu.is_none());
        let _ = std::fs::remove_dir_all(&dir);

        let (mut app, dir, _fakes, _fake) = live("chooser-one", Order::LaunchDeferred).await;
        app.perform(Action::Debug(DebugAction::ChooseSession));
        assert_eq!(last(&app), (Level::Info, "Only one debug session".to_string()));
        assert!(app.menu.is_none());
        let _ = std::fs::remove_dir_all(&dir);

        let (mut app, dir, _root, _child, _grandchild, _fakes) = three_levels("chooser-hidden").await;
        app.debug_panel.set_tab(DebugTab::Console);
        app.layout.hide(ToolWindowId::Debug);
        app.perform(Action::Debug(DebugAction::ChooseSession));
        assert_eq!(last(&app), (Level::Info, "The Debug window is not shown".to_string()));
        assert!(app.menu.is_none());
        assert_eq!(app.debug_panel.tab(), DebugTab::Console);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn session_chooser_selecting_a_parked_paused_session_shows_its_frames() {
        let (mut app, dir, _fakes, mut root, _child, a) = stopped_root_with_a_child("chooser-select").await;
        let ids: Vec<u64> = tree_rows(&app).iter().map(|r| r.0).collect();
        in_frames(&mut app);
        press(&mut app, KeyCode::Char('s'));
        app.menu = None;
        app.perform(Action::Debug(DebugAction::SelectSession(ids[1])));
        assert_eq!(selected_id(&app), ids[1]);
        press(&mut app, KeyCode::Char('s'));
        assert!(menu_rows(&app)[0].1);
        app.menu = None;
        let before = tree_rows(&app);
        app.perform(Action::Debug(DebugAction::SelectSession(999)));
        assert_eq!(tree_rows(&app), before, "an unknown id changes nothing");
        app.perform(Action::Debug(DebugAction::SelectSession(ids[0])));
        assert_eq!(selected_id(&app), ids[0]);
        let req = within("the root's stack", root.recv("stackTrace")).await;
        root.respond(&req, json!({"stackFrames": [frame_at(0, "add", &a, 3)]}));
        within("frames", dap_until(&mut app, |x| x.debug_panel.frame(0).is_some())).await;
        assert_eq!(names(&app), ["add"]);
        assert_eq!(selected_id(&app), ids[0]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn session_tree_a_parked_stop_selects_its_session() {
        let (mut app, dir, mut root, _child, _grandchild, _fakes) = three_levels("tree-parked-stop").await;
        let root_id = tree_rows(&app)[0].0;
        assert_ne!(selected_id(&app), root_id);
        root.event("stopped", json!({"reason": "breakpoint", "threadId": 1}));
        within("the root is selected", dap_until(&mut app, |a| selected_id(a) == root_id)).await;
        let req = within("the root's stack", root.recv("stackTrace")).await;
        assert_eq!(req["arguments"]["threadId"], json!(1));
        assert_eq!(app.debug.parked.len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn session_tree_parked_output_phase_and_exit_are_kept() {
        let (mut app, dir, mut fakes, root) = live("tree-parked-kept", Order::LaunchDeferred).await;
        fake_listen(&mut app);
        let _child = child_of(&mut app, &mut fakes, &root, json!({"name": "kid"})).await;
        let root_id = SessionId(tree_rows(&app)[0].0);
        let child_id = selected_id(&app);
        assert_ne!(child_id, root_id.0);
        output(&root, "stdout", "from the root\n");
        within("the root's output", console_until(&mut app, |x| console(x).contains(&"from the root".to_string()))).await;
        root.event("exited", json!({"exitCode": 3}));
        within("the root's exit code", dap_until(&mut app, |a| a.debug.live(root_id).is_some_and(|l| l.exit_code == Some(3)))).await;
        let generation = app.workspace.generation;
        app.dap_msg(DapMsg { generation, session: root_id, body: DapBody::Phase(Phase::Suspended) });
        let rows = app.debug.tree();
        assert_eq!(rows[0].phase, Phase::Suspended);
        assert_eq!(selected_id(&app), child_id, "the child stays selected");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Ctrl+F2 with the tree's `selected` session chosen: the adapters get `terminate` one level at a time.
    async fn stop_goes_deepest_first(name: &str, root_selected: bool) {
        let (mut app, dir, mut root, mut child, mut grandchild, _fakes) = three_levels(name).await;
        if root_selected {
            app.debug_select_session(SessionId(tree_rows(&app)[0].0));
        }
        ctrl_f2(&mut app);
        within("the grandchild's stop", grandchild.recv("terminate")).await;
        no_terminate(&mut child, "the child").await;
        no_terminate(&mut root, "the root").await;
        finish_stop(&mut grandchild).await;
        within("the grandchild's end", dap_until(&mut app, |a| a.debug.tree().len() == 2)).await;
        within("the child's stop", child.recv("terminate")).await;
        no_terminate(&mut root, "the root").await;
        finish_stop(&mut child).await;
        within("the child's end", dap_until(&mut app, |a| a.debug.tree().len() == 1)).await;
        within("the root's stop", root.recv("terminate")).await;
        finish_stop(&mut root).await;
        within("the root's end", dap_until(&mut app, gone)).await;
        assert_eq!(last(&app), (Level::Info, "Debug session stopped".to_string()));
        let retiring = app.debug.retiring.take().expect("the ends are retiring");
        within("the retire", retiring).await.expect("the retire task");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn session_tree_stop_ends_the_tree_deepest_first() {
        stop_goes_deepest_first("tree-stop-leaf", false).await;
        stop_goes_deepest_first("tree-stop-root", true).await;
    }

    /// A tree retired behind a slow earlier one still gets its first `Stop` at once; the parents wait for their child.
    #[tokio::test]
    async fn session_tree_retire_sends_the_deepest_stop_before_an_earlier_retire_ends() {
        let (mut app, dir, mut root, mut child, mut grandchild, _fakes) = three_levels("tree-retire-slow").await;
        app.debug.retiring = Some(tokio::spawn(std::future::pending::<()>()));
        let retiring = app.debug.retire().expect("a tree to retire");
        within("the grandchild's stop", grandchild.recv("terminate")).await;
        no_terminate(&mut child, "the child").await;
        no_terminate(&mut root, "the root").await;
        retiring.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn session_tree_a_child_end_reselects_its_parent() {
        let (mut app, dir, root, child, mut grandchild, _fakes) = three_levels("tree-child-end").await;
        let ids: Vec<u64> = tree_rows(&app).iter().map(|r| r.0).collect();
        grandchild.event("terminated", Value::Null);
        let disconnect = within("disconnect", grandchild.recv("disconnect")).await;
        grandchild.respond(&disconnect, Value::Null);
        within("the grandchild's end", dap_until(&mut app, |a| a.debug.tree().len() == 2)).await;
        assert_eq!(selected_id(&app), ids[1], "the child, not the root");
        assert!(!texts(&app).iter().any(|t| t.starts_with("Debug session")), "{:?}", texts(&app));
        child.close();
        within("the child's end", dap_until(&mut app, |a| a.debug.tree().len() == 1)).await;
        assert_eq!(last(&app), (Level::Warn, "Debug session 'main.js [1]' ended: adapter exited".to_string()));
        assert_eq!(selected_id(&app), ids[0]);
        drop(root);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn session_tree_a_mid_end_stops_its_subtree() {
        let (mut app, dir, root, child, mut grandchild, _fakes) = three_levels("tree-mid-end").await;
        child.close();
        within("the subtree's end", dap_until(&mut app, |a| a.debug.tree().len() == 1)).await;
        within("the grandchild's stop", grandchild.recv("terminate")).await;
        finish_stop(&mut grandchild).await;
        let retiring = app.debug.retiring.take().expect("the subtree is retiring");
        within("the retire", retiring).await.expect("the retire task");
        assert_eq!(selected_id(&app), tree_rows(&app)[0].0);
        drop(root);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_removed_sessions_late_output_gives_its_charge_back() {
        let (mut app, dir, root, child, mut grandchild, _fakes) = three_levels("gate-late-output").await;
        let gate = app.debug.root().expect("a root").gate.clone();
        child.close();
        within("the subtree's end", dap_until(&mut app, |a| a.debug.tree().len() == 1)).await;
        within("the grandchild's stop", grandchild.recv("terminate")).await;
        output(&grandchild, "stdout", "late\n");
        finish_stop(&mut grandchild).await;
        let retiring = app.debug.retiring.take().expect("the subtree is retiring");
        within("the retire", retiring).await.expect("the retire task");
        within("the charge back", console_until(&mut app, |_| gate.queued() == 0)).await;
        drop(root);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn session_tree_the_root_end_ends_all() {
        let (mut app, dir, mut root, mut child, mut grandchild, _fakes) = three_levels("tree-root-end").await;
        root.event("terminated", Value::Null);
        let disconnect = within("disconnect", root.recv("disconnect")).await;
        root.respond(&disconnect, Value::Null);
        within("the root's end", dap_until(&mut app, gone)).await;
        assert!(app.debug.tree().is_empty());
        assert_eq!(last(&app), (Level::Info, "Debug session ended".to_string()));
        within("the grandchild's stop", grandchild.recv("terminate")).await;
        no_terminate(&mut child, "the child").await;
        finish_stop(&mut grandchild).await;
        within("the child's stop", child.recv("terminate")).await;
        finish_stop(&mut child).await;
        let retiring = app.debug.retiring.take().expect("the tree is retiring");
        within("the retire", retiring).await.expect("the retire task");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn session_tree_breakpoint_edits_reach_every_session() {
        let (mut app, dir, mut fakes, mut root) = live("tree-edits", Order::LaunchDeferred).await;
        fake_listen(&mut app);
        let mut child = child_of(&mut app, &mut fakes, &root, json!({"name": "kid"})).await;
        within("the child's start", dap_until(&mut app, |a| a.debug.tree().iter().all(|r| r.phase != Phase::Initializing))).await;
        let a = six(&mut app);
        toggle(&mut app, &a, 3);
        app.on_tick();
        for fake in [&mut root, &mut child] {
            let set = within("setBreakpoints", fake.recv("setBreakpoints")).await;
            assert_eq!(lines(&set), vec![4]);
            assert_eq!(source(&set), a.to_string_lossy());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A root and a child, both started, with marks on `a.log` lines 1 and 3 (0-based); answers are injected.
    #[allow(clippy::type_complexity)]
    async fn two_sessions(name: &str) -> (App, PathBuf, UnboundedReceiver<FakeAdapter>, FakeAdapter, FakeAdapter, PathBuf, u64, u64) {
        let (mut app, dir, mut fakes, root) = live(name, Order::LaunchDeferred).await;
        fake_listen(&mut app);
        let a = six(&mut app);
        toggle(&mut app, &a, 1);
        toggle(&mut app, &a, 3);
        let child = child_of(&mut app, &mut fakes, &root, json!({"name": "kid"})).await;
        within("both started", dap_until(&mut app, |a| a.debug.tree().iter().all(|r| r.phase != Phase::Initializing))).await;
        let ids: Vec<u64> = tree_rows(&app).iter().map(|r| r.0).collect();
        (app, dir, fakes, root, child, a, ids[0], ids[1])
    }

    fn answered_by(app: &mut App, session: u64, path: &Path, requested: Vec<usize>, result: Vec<crate::dap::protocol::Breakpoint>) {
        let generation = app.workspace.generation;
        app.dap_msg(DapMsg {
            generation,
            session: SessionId(session),
            body: DapBody::Breakpoints { source: path.to_path_buf(), requested, result },
        });
    }

    fn changed_by(app: &mut App, session: u64, reason: &str, v: Value) {
        let generation = app.workspace.generation;
        let body = DapBody::BreakpointChanged(BreakpointEvent { reason: reason.into(), breakpoint: bp(v) });
        app.dap_msg(DapMsg { generation, session: SessionId(session), body });
    }

    #[tokio::test]
    async fn session_tree_a_childs_pending_answer_keeps_a_verified_mark() {
        let (mut app, dir, _fakes, _root, _child, a, root, child) = two_sessions("tree-verdict-keep").await;
        let pending = || bp(json!({"id": 1, "verified": false, "reason": "pending"}));
        let other = || bp(json!({"id": 2, "verified": true}));
        answered_by(&mut app, root, &a, vec![1, 3], vec![bp(json!({"id": 1, "verified": true, "line": 3})), other()]);
        answered_by(&mut app, child, &a, vec![1, 3], vec![pending(), other()]);
        let m = state(&app, &a, 1);
        assert_eq!((m.state, m.adapter_line), (BpState::Verified, Some(2)));
        assert_eq!(m.verdict(child).unwrap().state, BpState::Pending);
        answered_by(&mut app, child, &a, vec![1, 3], vec![bp(json!({"id": 1, "verified": true})), other()]);
        answered_by(&mut app, root, &a, vec![1, 3], vec![pending(), other()]);
        let m = state(&app, &a, 1);
        assert_eq!((m.state, m.adapter_line), (BpState::Verified, None), "the lowest verified session's line");
        answered_by(&mut app, child, &a, vec![1, 3], vec![pending(), other()]);
        assert_eq!(state(&app, &a, 1).state, BpState::Pending);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn session_tree_breakpoint_ids_belong_to_their_session() {
        let (mut app, dir, _fakes, _root, _child, a, root, child) = two_sessions("tree-verdict-ids").await;
        let pending = |id: i64| bp(json!({"id": id, "verified": false, "reason": "pending"}));
        answered_by(&mut app, root, &a, vec![1, 3], vec![pending(1), pending(2)]);
        answered_by(&mut app, child, &a, vec![1, 3], vec![pending(2), pending(1)]);
        changed_by(&mut app, child, "changed", json!({"id": 1, "verified": true}));
        assert_eq!(state(&app, &a, 3).state, BpState::Verified);
        assert_eq!(state(&app, &a, 1).state, BpState::Pending);
        changed_by(&mut app, root, "removed", json!({"id": 1, "verified": true}));
        assert_eq!(state(&app, &a, 1).state, BpState::Pending, "the child's pending outranks the root's failed");
        assert_eq!(state(&app, &a, 1).verdict(root).unwrap().state, BpState::Failed);
        changed_by(&mut app, root, "changed", json!({"id": 2, "verified": true, "line": 5}));
        let m = state(&app, &a, 3);
        assert_eq!((m.state, m.adapter_line), (BpState::Verified, Some(4)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn session_tree_a_childs_end_drops_its_verdicts() {
        let (mut app, dir, _fakes, _root, child_fake, a, root, child) = two_sessions("tree-verdict-end").await;
        answered_by(&mut app, root, &a, vec![1, 3], vec![bp(json!({"id": 1, "verified": false})), bp(json!({"id": 2, "verified": false}))]);
        answered_by(&mut app, child, &a, vec![1, 3], vec![bp(json!({"id": 1, "verified": true})), bp(json!({"id": 2, "verified": true}))]);
        assert_eq!(state(&app, &a, 1).state, BpState::Verified);
        child_fake.close();
        within("the child's end", dap_until(&mut app, |a| a.debug.tree().len() == 1)).await;
        let m = state(&app, &a, 1);
        assert_eq!(m.state, BpState::Pending);
        assert!(m.verdict(child).is_none());
        assert_eq!(m.verdicts.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn session_tree_tells_no_mark_as_never_placed() {
        let (mut app, dir, _fakes, mut root_fake, _child_fake, a, root, child) = two_sessions("tree-no-unplaced").await;
        let pending = |id: i64| bp(json!({"id": id, "verified": false, "reason": "pending"}));
        // The tick sends the marks, so the root has them in `sent` and would tell them at its stop.
        app.on_tick();
        for session in [root, child] {
            answered_by(&mut app, session, &a, vec![1, 3], vec![pending(1), pending(2)]);
        }
        inject(&mut app, DapBody::Exited(0));
        assert!(console(&app).iter().all(|t| !t.contains("not placed")), "{:?}", console(&app));
        within("the root's stop", stop_at(&mut app, &mut root_fake, 7, &a, 2)).await;
        assert!(console(&app).iter().all(|t| !t.contains("not placed")), "{:?}", console(&app));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn session_tree_no_child_while_stopping() {
        let (mut app, dir, mut fakes, mut root) = live("tree-no-child-stopping", Order::LaunchDeferred).await;
        fake_listen(&mut app);
        ctrl_f2(&mut app);
        root.request("startDebugging", json!({"request": "launch", "configuration": {"name": "late"}}));
        pump_a_while(&mut app).await;
        assert!(fakes.try_recv().is_err(), "a child adapter was connected");
        assert_eq!(tree_rows(&app).len(), 1);
        cooperate(&mut root).await;
        within("the end", dap_until(&mut app, gone)).await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn session_tree_a_child_that_cannot_dial_ends_alone() {
        let (mut app, dir) = test_app("tree-cannot-dial");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let script = "echo \"Debug server listening at 127.0.0.1:$1\"; exec sleep 30";
        let command = ["sh", "-c", script, "sh", listener.local_addr().unwrap().port().to_string().as_str()].map(String::from).to_vec();
        listen_adapter(&mut app, command, None);
        app.debug.connect_wait = Some(Duration::from_millis(300));
        shift_f9(&mut app);
        handle_next(&mut app, |m| matches!(m, AppMsg::DebugReady { .. })).await;
        let pid = app.debug.session.as_ref().unwrap().client.pid().expect("a process group");
        let mut root = fake::over_stream(accepted(&listener).await, caps(), Order::InitializedFirst);
        within("the root's start", async { while root.next().await["command"] != "configurationDone" {} }).await;
        within("root running", dap_until(&mut app, |a| a.debug.phase() == Some(Phase::Running))).await;
        let root_id = selected_id(&app);

        // Held and never listening: every dial is refused, and no other socket can take the port.
        let dead = tokio::net::TcpSocket::new_v4().unwrap();
        dead.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let port = dead.local_addr().unwrap().port();
        let configuration = json!({"name": "Subprocess 7", "connect": {"host": "127.0.0.1", "port": port}});
        root.request("startDebugging", json!({"request": "attach", "configuration": configuration}));
        let error = format!("Debug adapter 'lis' did not accept a connection at 127.0.0.1:{port} within 300ms");
        within("the dial's toast", dap_until(&mut app, |a| texts(a).contains(&error))).await;
        let ended = "Debug session 'Subprocess 7' ended: adapter exited".to_string();
        within("the child's end", dap_until(&mut app, |a| texts(a).contains(&ended))).await;
        assert_eq!(tree_rows(&app).len(), 1);
        assert_eq!(selected_id(&app), root_id);
        assert_eq!(app.debug.phase(), Some(Phase::Running));
        let at = |t: &String| texts(&app).iter().position(|x| x == t).unwrap();
        assert!(at(&error) < at(&ended));

        ctrl_f2(&mut app);
        let done = cooperate_all(vec![root]);
        within("the end", dap_until(&mut app, gone)).await;
        within("the fakes", done).await.expect("the fakes task");
        if let Some(retiring) = app.debug.retiring.take() {
            within("the retire", retiring).await.expect("the retire task");
        }
        assert!(group_gone(pid).await, "the adapter's group is still there");
        drop(dead);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
