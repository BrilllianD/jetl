//! The debug session's state, App-free: `DebugState` (the session tree of `Live`s, the start seq, `retiring`, the build
//! stage, the inline-value keys, the saved exception filters). `P` is what Attach to Process runs with the chosen pid;
//! the App's is `app::debug::Pick`. The `impl App` glue is `app/debug.rs`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use tokio::task::JoinHandle;

use super::build::Artifact;
use super::client::{DapClient, ListenAddr};
use super::config::{Prepared, StartRequest};
use super::console::ConsoleGate;
use super::protocol::{OutputEvent, StoppedEvent};
use super::session::{Command, Phase, SessionId, SourceBreakpoint};
use crate::session::SavedFilter;
use crate::util::proc::kill_group;

/// The live session. Gone from `DebugState` as soon as it ends or is replaced, so its later messages are dropped.
pub(crate) struct Live {
    pub(crate) id: SessionId,
    /// The `AdapterConfig` name: the key of the saved exception filters.
    pub(crate) adapter: String,
    /// `launch` or `attach`: an attach is detached, not killed, and ends with its own text.
    pub(crate) request: StartRequest,
    /// What the start check says when the program shows no sign.
    pub(crate) not_started: String,
    pub(crate) client: DapClient,
    pub(crate) phase: Phase,
    pub(crate) exit_code: Option<i64>,
    /// A user Stop: its end is reported as a stop, without the exit code gdb makes up for a killed program.
    pub(crate) stop_requested: bool,
    /// What the adapter was last told, per source, as sent: never an empty list, a cleared source leaves it.
    pub(crate) sent: BTreeMap<PathBuf, Vec<SourceBreakpoint>>,
    /// gdb's wire quirks, handled by `wire_breakpoints`: a line end after a log message, and a hit count N sent as N-1
    /// hits to skip.
    pub(crate) gdb_wire: bool,
    /// The breakpoints of the start that gdb has yet to speak of: `sent` at launch, less each pair `early_gdb_line` took.
    pub(crate) early: BTreeMap<PathBuf, Vec<usize>>,
    /// The marks still pending at the first stop or the exit have been told to the Console. A session tree tells none: a
    /// mark pending in one process may be placed by one that starts later (yman 500).
    pub(crate) told_unplaced: bool,
    /// A session under gdb whose program has shown no sign yet: see debug_start_answer.
    pub(crate) start_unproven: bool,
    /// The sources in `sent` that had an open buffer at the last comparison.
    pub(crate) open: BTreeSet<PathBuf>,
    /// The epoch of the last `Stopped` or `Running`; the tag of the requests the App makes.
    pub(crate) epoch: u64,
    /// The program's output goes to the Console thread; dropping this ends it after it flushed what it holds.
    pub(crate) console: std::sync::mpsc::Sender<OutputEvent>,
    /// The bytes of `output` events not yet fed to the Console thread; `dap_msg` gives back a line it hides.
    pub(crate) gate: Arc<ConsoleGate>,
    /// What is known of the adapter, since no capability tells: true when `start` and `count` are checked to
    /// bound its answer, so a hint above `UNPAGED_LIMIT` may be asked. Only gdb is.
    pub(crate) trusted_paging: bool,
    /// Run to Cursor, from Alt+F9 until the next stop: see `debug_run_to_cursor`.
    pub(crate) run_to: Option<RunTo>,
    /// Open from the answer that placed a fresh temporary breakpoint to the next stop.
    pub(crate) run_to_quiet: Option<RunToQuiet>,
    /// The adapter's memory, watched once a second.
    pub(crate) mem: MemWatch,
    /// The last resume was an instruction step: its stop shows the top frame, source or not.
    pub(crate) instruction_step: bool,
    /// The resume asked for is an instruction step; `instruction_step` takes it once the step is sent (`Running`).
    pub(crate) instruction_wanted: bool,
    /// The address a `listen` adapter was dialed at, set once the dial succeeded; `None` for any other transport.
    /// A child holds a clone of its root's.
    pub(crate) listen: Option<ListenAddr>,
    /// The session that asked for this one with `startDebugging`; `None` for the root.
    pub(crate) parent: Option<SessionId>,
    /// What the session list calls it: the run configuration's name for the root, the child's `configuration.name`.
    pub(crate) name: String,
    /// The last stop, shown again when the session is selected; cleared by `Running`.
    pub(crate) last_stop: Option<StoppedEvent>,
    /// `Command::Stop` was sent to this session by a user Stop of the tree.
    pub(crate) stop_sent: bool,
}

/// One row of the session tree.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SessionRow {
    pub(crate) id: SessionId,
    pub(crate) depth: usize,
    pub(crate) name: String,
    pub(crate) phase: Phase,
    pub(crate) selected: bool,
}

/// The adapter's `VmRSS` at which one Warn is raised: gdb passes it under a program that floods its output.
pub(crate) const MEM_WARN_BYTES: u64 = 1 << 30;
/// How often the adapter's memory is read.
pub(crate) const MEM_EVERY: Duration = Duration::from_secs(1);

/// The adapter's memory, watched once a second; per session, since `Live` is.
#[derive(Default)]
pub(crate) struct MemWatch {
    next: Option<Instant>,
    pub(crate) asking: bool,
    warned: bool,
}

impl MemWatch {
    /// Whether to read now: not while a read is in flight, and not before `next`. Marks the read as asked and sets
    /// `next = now + MEM_EVERY`.
    pub(crate) fn ask(&mut self, now: Instant) -> bool {
        if self.asking || self.next.is_some_and(|t| now < t) {
            return false;
        }
        self.asking = true;
        self.next = Some(now + MEM_EVERY);
        true
    }

    /// A reading came back: clears `asking`. `Some(bytes)` only for the first one at or above `MEM_WARN_BYTES`.
    pub(crate) fn answered(&mut self, kb: Option<u64>) -> Option<u64> {
        self.asking = false;
        let bytes = kb?.saturating_mul(1024);
        if self.warned || bytes < MEM_WARN_BYTES {
            return None;
        }
        self.warned = true;
        Some(bytes)
    }
}

/// Run to Cursor's temporary `setBreakpoints` entry: never a mark, never in `Live::sent`.
pub(crate) struct RunTo {
    pub(crate) source: PathBuf,
    /// 0-based, the caret's line: every request of `source` carries a plain entry here, in place of a mark's.
    pub(crate) line: usize,
    /// `Live::epoch` when it was asked: the answer resumes only from that same pause.
    pub(crate) epoch: u64,
    /// The adapter placed it; it stays until the next stop or the end.
    pub(crate) answered: bool,
}

/// gdb's own Console lines about a fresh Run to Cursor breakpoint, which come just after its answer.
pub(crate) struct RunToQuiet {
    pub(crate) id: i64,
    pub(crate) source: PathBuf,
    /// 0-based, as requested.
    pub(crate) line: usize,
}

/// How adapters are reached: processes, or in-process fakes in tests.
#[derive(Default)]
pub(crate) enum Connector {
    #[default]
    Process,
    #[cfg(test)]
    Fake(Box<dyn FnMut() -> std::io::Result<crate::lsp::client::Conn> + Send>),
}

/// Kills the build's process group when dropped: a replace, a Stop, a root switch, a quit, or the app going.
/// The id is 0 once the leader is reaped, so a reused id is never signalled.
pub(crate) struct BuildGroup(pub(crate) Arc<AtomicU32>);

impl Drop for BuildGroup {
    fn drop(&mut self) {
        kill_group(self.0.load(Ordering::SeqCst));
    }
}

/// A build step that is running; its `DebugBuilt` is what ends the stage.
pub(crate) struct Building {
    pub(crate) _group: BuildGroup,
    pub(crate) prepared: Prepared,
    pub(crate) session: SessionId,
    /// The build words ask for Cargo's JSON stream, so a build without an executable is not a missing flag.
    pub(crate) json: bool,
}

/// A finished build that made several executables, waiting for the user to pick one.
pub(crate) struct Choice {
    pub(crate) prepared: Prepared,
    pub(crate) session: SessionId,
    pub(crate) artifacts: Vec<Artifact>,
    /// The dialog was opened.
    pub(crate) offered: bool,
}

/// What the inline values on screen were built from; when it changes, they are built again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct InlineKey {
    pub(crate) seq: u64,
    pub(crate) loaded: usize,
    pub(crate) buffer: crate::editor::buffer::BufferId,
    pub(crate) version: u64,
    pub(crate) line: usize,
    /// `InlineExtra::revision`: the members arrived.
    pub(crate) extra: u64,
}

/// The C++ members of the frame's `this`, asked once per selection seq (yman 487).
#[derive(Default)]
pub(crate) struct InlineExtra {
    /// Selection seq these belong to; another seq resets them.
    pub(crate) seq: u64,
    /// Bumped by every answer, so `InlineKey` changes and the labels are rebuilt.
    pub(crate) revision: u64,
    pub(crate) members: Members,
    /// The member expressions asked, in ask order; `None` until answered or when the answer shows nothing.
    pub(crate) evals: Vec<(String, Option<String>)>,
    /// How many leading `evals` were sent; the rest stay unsent past `INLINE_EVAL_CAP`.
    pub(crate) sent: usize,
    /// Buffer, version and frame line of the last collection of `evals`, so the tick does not reparse.
    pub(crate) expr_key: Option<(crate::editor::buffer::BufferId, u64, usize)>,
}

/// Member-expression `evaluate`s sent per selection seq, failed ones included; `*this` does not count.
pub(crate) const INLINE_EVAL_CAP: usize = 16;

#[derive(Default)]
pub(crate) enum Members {
    #[default]
    Unasked,
    Asked,
    Loaded(Vec<(String, String)>),
    Failed,
}

pub struct DebugState<P> {
    /// The selected session; the readers of the one session work on it.
    pub(crate) session: Option<Live>,
    /// The rest of the session tree, ascending id.
    pub(crate) parked: Vec<Live>,
    /// The key of the inline values now in a buffer.
    pub(crate) inline: Option<InlineKey>,
    /// The members of `this` for the inline values.
    pub(crate) inline_extra: InlineExtra,
    /// The last `SessionId` handed out.
    pub(crate) next_id: u64,
    /// How long a `client-addr` adapter has to connect, and how long a `listen` or child-session dial retries; `None` is
    /// `CONNECT_WAIT`. Tests shorten it.
    pub(crate) connect_wait: Option<Duration>,
    /// `debug.start`s so far; only the newest one's `DebugReady` is used.
    pub(crate) seq: u64,
    /// A `DebugReady` of the current seq is on its way.
    pub(crate) starting: bool,
    /// The end of what is stopping or preparing: a new start waits for it, so two adapters never overlap.
    pub(crate) retiring: Option<JoinHandle<()>>,
    /// Sessions taken out of a tree that lives on, with their Console gate: their output still on the bus gives its charge back to it.
    gone: Vec<(SessionId, std::sync::Weak<ConsoleGate>)>,
    pub(crate) connector: Connector,
    /// The Debug window was shown by a first start in this run; a later start leaves it as the user has it.
    pub(crate) window_shown: bool,
    pub(crate) building: Option<Building>,
    pub(crate) choice: Option<Choice>,
    /// The read the debugger is waiting for, as a ticket and a 0-based line: the newest stop's or choice's, if it needed one.
    /// A read with another ticket is over, and `debug_file_loaded` drops it. Never `App::pending_goto`, which is the user's.
    pub(crate) view: Option<(u64, usize)>,
    /// The last ticket handed out.
    pub(crate) next_view: u64,
    /// The Evaluate dialog's check `Add to watches`, as the user left it.
    pub(crate) add_watch: bool,
    /// Each adapter's exception filters as it last declared them, with the user's choices; per root, saved with the session.
    pub(crate) exception_filters: BTreeMap<String, Vec<SavedFilter>>,
    /// The open Attach to Process picker's callback.
    pub(crate) pick: Option<P>,
    /// `debug_pick_process` calls so far; only the newest one's list is shown.
    pub(crate) pick_seq: u64,
    /// `ptrace_scope` as the newest process list read it.
    pub(crate) ptrace_scope: Option<u8>,
}

impl<P> Default for DebugState<P> {
    fn default() -> Self {
        Self {
            session: None,
            parked: Vec::new(),
            inline: None,
            inline_extra: InlineExtra::default(),
            next_id: 0,
            connect_wait: None,
            seq: 0,
            starting: false,
            retiring: None,
            gone: Vec::new(),
            connector: Connector::default(),
            window_shown: false,
            building: None,
            choice: None,
            view: None,
            next_view: 0,
            add_watch: false,
            exception_filters: BTreeMap::new(),
            pick: None,
            pick_seq: 0,
            ptrace_scope: None,
        }
    }
}

impl<P> DebugState<P> {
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
    pub(crate) fn inline_extra_for(&mut self, seq: u64) -> &mut InlineExtra {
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
    pub(crate) fn lives(&self) -> impl Iterator<Item = &Live> {
        self.session.iter().chain(self.parked.iter())
    }

    pub(crate) fn lives_mut(&mut self) -> impl Iterator<Item = &mut Live> {
        self.session.iter_mut().chain(self.parked.iter_mut())
    }

    pub(crate) fn live(&self, id: SessionId) -> Option<&Live> {
        self.lives().find(|l| l.id == id)
    }

    pub(crate) fn live_mut(&mut self, id: SessionId) -> Option<&mut Live> {
        self.lives_mut().find(|l| l.id == id)
    }

    /// The session the tree was started with.
    pub(crate) fn root(&self) -> Option<&Live> {
        self.lives().find(|l| l.parent.is_none())
    }

    /// Takes the session `id` and all below it out of the tree, deepest first, a higher id first among equals, `id` last.
    pub(crate) fn take_subtree(&mut self, id: SessionId) -> Vec<Live> {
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
    pub(crate) fn release_gone(&self, id: SessionId, e: &OutputEvent) {
        if let Some(g) = self.gone.iter().find(|(i, _)| *i == id).and_then(|(_, g)| g.upgrade()) {
            g.release(e);
        }
    }

    /// Takes the whole tree, deepest first, a higher id first among equals, the root last.
    pub(crate) fn take_tree(&mut self) -> Vec<Live> {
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
    pub(crate) fn tree(&self) -> Vec<SessionRow> {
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
    pub(crate) fn retire(&mut self) -> Option<JoinHandle<()>> {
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
    pub(crate) fn retire_clients(&mut self, clients: Vec<DapClient>) {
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
    pub(crate) fn pending_build(&self) -> bool {
        self.building.is_some() || self.choice.is_some()
    }

    pub(crate) fn new_session_id(&mut self) -> SessionId {
        self.next_id += 1;
        SessionId(self.next_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn session_ids_are_never_reused_after_the_tree_is_taken() {
        let mut s = DebugState::<()>::default();
        let a = s.new_session_id();
        let b = s.new_session_id();
        assert!(b.0 > a.0);
        assert!(s.take_tree().is_empty());
        let c = s.new_session_id();
        assert!(c.0 > b.0);
        assert!(s.live(a).is_none());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn dropping_a_build_group_kills_the_whole_group() {
        use std::process::Stdio;
        use tokio::io::AsyncBufReadExt;

        let mut cmd = tokio::process::Command::new("sh");
        cmd.args(["-c", "sleep 30 & echo $!; wait"]).stdout(Stdio::piped());
        crate::util::proc::new_session(&mut cmd);
        let mut child = cmd.spawn().expect("spawn sh");
        let leader = child.id().expect("leader pid");
        let _cleanup = crate::util::KillGroupOnDrop(leader);
        let mut lines = tokio::io::BufReader::new(child.stdout.take().expect("piped stdout")).lines();
        let line = tokio::time::timeout(Duration::from_secs(10), lines.next_line()).await.expect("sh printed no pid within 10 s");
        let grandchild: u32 = line.expect("read").expect("a pid line").trim().parse().expect("numeric pid");
        assert!(crate::util::process_running(grandchild) && crate::util::process_running(leader), "the group runs before the drop");
        drop(BuildGroup(Arc::new(AtomicU32::new(leader))));
        assert!(crate::util::process_gone(grandchild).await, "the grandchild still runs after the group was dropped");
        assert!(crate::util::process_gone(leader).await, "the group leader still runs after the group was dropped");
    }
}
