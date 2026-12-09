//! The debug session's state: the session tree (`Live`), and from the next commit `DebugState`; the `impl App`
//! glue is `app/debug.rs`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::client::{DapClient, ListenAddr};
use super::config::StartRequest;
use super::console::ConsoleGate;
use super::protocol::{OutputEvent, StoppedEvent};
use super::session::{Phase, SessionId, SourceBreakpoint};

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
}
