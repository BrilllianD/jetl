//! Request state the LSP service holds, and what the tick-driven features
//! share: the per-feature debounce ([`Debounce`]), the visible range plus one
//! screen ([`padded_lines`]) and the not-ready retry ([`Retries`],
//! [`Debounce::retry_not_ready`]). The cancel of a request in flight is
//! `App::cancel_inflight`. The delays and the keys stay in each feature.

use std::collections::{HashMap, VecDeque};
use std::ops::Range;
use std::time::{Duration, Instant};

use lsp_types::{CodeActionOrCommand, Command, CompletionItem, SemanticTokensLegend, WorkspaceEdit};
use nucleo_matcher::Matcher;
use ropey::Rope;

use crate::editor::buffer::BufferId;
use crate::files::ops::FsOp;
use crate::lsp::completion::Origin;
use crate::lsp::transport::ResponseError;
use crate::lsp::{DocTag, EditOrigin, Inflight, pos};
use crate::symbols::index::SymbolEntry;

/// The error code jetl gives a request that got no answer in time
/// (`lsp::client`).
pub(crate) const TIMED_OUT: i64 = -32803;

/// Most retries of one request kind after a not-ready answer, per buffer
/// version.
pub(crate) const MAX_RETRIES: u32 = 3;

/// Retries of one request kind after a not-ready answer, per buffer version.
#[derive(Debug, Default)]
pub(crate) struct Retries {
    at: Option<(BufferId, u64)>,
    count: u32,
}

impl Retries {
    /// A not-ready failure for `buffer` at `version`: the wait before asking
    /// again (`base * 2^(n-1)` for retry n), or `None` once [`MAX_RETRIES`]
    /// are used. Another (buffer, version) starts the count over.
    pub(crate) fn next(&mut self, buffer: BufferId, version: u64, base: Duration) -> Option<Duration> {
        if self.at != Some((buffer, version)) {
            self.at = Some((buffer, version));
            self.count = 0;
        }
        if self.count >= MAX_RETRIES {
            return None;
        }
        self.count += 1;
        Some(base * 2u32.pow(self.count - 1))
    }

    /// A good answer: forget the count.
    pub(crate) fn reset(&mut self) {
        *self = Self::default();
    }
}

/// Buffer, `Buffer::version`, visible lines.
pub(crate) type LinesKey = (BufferId, u64, Range<usize>);

/// The debounce of one tick feature: the key, when it last changed, how long
/// it must hold, and whether the request for it was made (or found pointless).
#[derive(Debug)]
pub(crate) struct Debounce<K> {
    key: Option<K>,
    since: Option<Instant>,
    wait: Duration,
    done: bool,
}

impl<K> Default for Debounce<K> {
    fn default() -> Self {
        Self { key: None, since: None, wait: Duration::ZERO, done: false }
    }
}

impl<K: PartialEq> Debounce<K> {
    /// `key` is the current one. A new key restarts the debounce with `delay`
    /// and returns `true`: the caller cancels its request and returns.
    pub(crate) fn settle(&mut self, key: K, now: Instant, delay: Duration) -> bool {
        if self.key.as_ref() == Some(&key) {
            return false;
        }
        self.key = Some(key);
        self.since = Some(now);
        self.wait = delay;
        self.done = false;
        true
    }

    /// The key has held for its wait and no request was made for it yet.
    pub(crate) fn due(&self, now: Instant) -> bool {
        !self.done && self.since.is_some_and(|s| now >= s + self.wait)
    }

    /// The request for the key was made (or found pointless).
    pub(crate) fn finish(&mut self) {
        self.done = true;
    }

    /// Whether [`Self::finish`] ran for the current key.
    #[cfg(test)]
    pub(crate) fn is_done(&self) -> bool {
        self.done
    }

    /// Forget the key: the next tick starts the debounce over.
    pub(crate) fn forget(&mut self) {
        self.key = None;
        self.done = false;
    }
}

impl Debounce<LinesKey> {
    /// An error answer for (`buffer`, `version`): when it is a not-ready one
    /// for the current key and retries are left, ask again after the
    /// back-off.
    pub(crate) fn retry_not_ready(
        &mut self,
        retries: &mut Retries,
        code: i64,
        buffer: BufferId,
        version: u64,
        delay: Duration,
        now: Instant,
    ) {
        if [TIMED_OUT, ResponseError::CONTENT_MODIFIED].contains(&code)
            && self.key.as_ref().is_some_and(|(id, v, _)| *id == buffer && *v == version)
            && let Some(w) = retries.next(buffer, version, delay)
        {
            self.done = false;
            self.since = Some(now);
            self.wait = w;
        }
    }
}

/// `visible` plus one screen above and below, as lines and as an LSP range
/// (the end is the end of the text when the lines reach it).
pub(crate) fn padded_lines(rope: &Rope, visible: &Range<usize>) -> (Range<usize>, lsp_types::Range) {
    let h = visible.len();
    let lo = visible.start.saturating_sub(h);
    let hi = (visible.end + h).min(rope.len_lines());
    let start = pos::position(rope, rope.line_to_char(lo));
    let end = pos::position(rope, if hi < rope.len_lines() { rope.line_to_char(hi) } else { rope.len_chars() });
    (lo..hi, lsp_types::Range::new(start, end))
}

/// The lightbulb's debounce and its request in flight (in `LspService`).
#[derive(Debug, Default)]
pub(crate) struct Lightbulb {
    /// Buffer, `Buffer::version`, caret line, `DiagnosticStore::version`.
    pub(crate) tick: Debounce<(BufferId, u64, usize, u64)>,
    /// The request in flight and the line it asks about.
    pub(crate) req: Option<(Inflight, usize)>,
}

/// The document highlight's debounce and its request in flight (in `LspService`).
#[derive(Debug, Default)]
pub(crate) struct DocHighlightReqs {
    /// Buffer, `Buffer::version`, caret word.
    pub(crate) tick: Debounce<(BufferId, u64, Option<Range<usize>>)>,
    /// The request in flight and the word it asks about.
    pub(crate) req: Option<(Inflight, Range<usize>)>,
}

/// The hints' debounce and its request in flight (in `LspService`).
#[derive(Debug, Default)]
pub(crate) struct InlayReqs {
    /// Buffer, `Buffer::version`, visible lines; wait is `INLAY_DELAY` or
    /// the back-off.
    pub(crate) tick: Debounce<LinesKey>,
    /// Not-ready answers for the current buffer version.
    pub(crate) retries: Retries,
    /// The request in flight and the lines it asks for.
    pub(crate) req: Option<(Inflight, Range<usize>)>,
}

/// The tokens' debounce and its request in flight (in `LspService`).
#[derive(Debug, Default)]
pub(crate) struct SemanticReqs {
    /// Buffer, `Buffer::version`, and the visible lines for a range-only
    /// server (else `0..0`); wait is `SEMANTIC_DELAY` or the back-off.
    pub(crate) tick: Debounce<LinesKey>,
    /// Not-ready answers for the current buffer version.
    pub(crate) retries: Retries,
    /// The request in flight, the legend it decodes with, and the lines it asks for (`None` = `/full`).
    pub(crate) req: Option<(Inflight, SemanticTokensLegend, Option<Range<usize>>)>,
}

/// Completion requests (in `LspService`).
#[derive(Default)]
pub(crate) struct CompletionReqs {
    /// The newest completion request: its seq, where it was made, and
    /// whether it was asked for (Ctrl+Space; an empty answer says so).
    pub request: Option<(u64, Origin, bool)>,
    /// An accepted item waiting for its resolve.
    pub accepting: Option<Accepting>,
    /// The resolve for the documentation panel: its seq, the popup's
    /// origin and the item index.
    pub docs: Option<(u64, Origin, usize)>,
    pub matcher: Matcher,
}

/// An accepted item waiting for `completionItem/resolve`.
pub(crate) struct Accepting {
    pub(crate) seq: u64,
    pub(crate) item: CompletionItem,
    pub(crate) origin: Origin,
    pub(crate) deadline: Instant,
}

/// Rename and context action requests (in `LspService`).
#[derive(Default)]
pub(crate) struct EditReqs {
    /// The rename in flight: its seq, the old name and the new name.
    pub(crate) rename: Option<(u64, String, String)>,
    /// The server's rename answer that waits for `workspace/willRenameFiles` (`rename_needs_file_edits`).
    pub(crate) rename_files: Option<PendingRenameFiles>,
    /// The name in the rename dialog when it opened.
    pub(crate) rename_old: String,
    /// The rename dialog's "Search in comments and strings", as last answered. Kept for the session, not persisted.
    pub(crate) rename_in_text: bool,
    /// The caret of the SCIP rename being built, for its fallback.
    pub(crate) scip_rename: Option<DocTag>,
    /// The seq of the newest textual-rename candidates job; an older answer is dropped.
    pub(crate) text_rename_seq: u64,
    /// The context actions in the dialog, with the seq of their request.
    pub(crate) actions: Option<(u64, Vec<(String, CodeActionOrCommand)>)>,
    /// Alt+Enter's request to several servers, until its dialog is open and no answer is due.
    pub(crate) merge: Option<ContextMerge>,
    /// The edit waiting for the user's confirmation.
    pub(crate) confirm: Option<PendingConfirm>,
    /// The command in flight, for the unversioned edits it sends back.
    pub(crate) command: Option<CommandGuard>,
}

/// Alt+Enter's context actions when extra servers are asked too: the main server's request and one
/// per owning extra, their rows collected until the main answer is in (an extra's slow or failing
/// answer never holds the list).
pub(crate) struct ContextMerge {
    /// The main request's tag (its seq, or a fresh one when it was not sent); the dialog's id.
    pub(crate) tag: DocTag,
    /// The main request's seq while unanswered.
    pub(crate) main: Option<u64>,
    /// The main server's name once it answered; its rows carry no suffix.
    pub(crate) main_server: Option<String>,
    /// The main answer was an error (toasted unless cancelled or content-modified).
    pub(crate) main_failed: bool,
    /// (server, seq, request id) of each extra request unanswered.
    pub(crate) extras: Vec<(String, u64, i64)>,
    pub(crate) rows: Vec<(String, CodeActionOrCommand)>,
    /// The dialog was opened.
    pub(crate) shown: bool,
}

/// A rename answer that holds file renames and no text edit, held until the answering server's
/// `workspace/willRenameFiles` answer (`PendingTag::RenameFileEdits(seq)`) supplies the edits for their uses.
pub(crate) struct PendingRenameFiles {
    pub(crate) seq: u64,
    /// `Workspace::generation` when the request was sent; an answer after a root change is dropped.
    pub(crate) generation: u64,
    /// The server that answered the rename and is asked.
    pub(crate) server: String,
    /// The rename request's tag: the answer is dropped when its buffer is gone or changed meanwhile.
    pub(crate) doc: DocTag,
    /// The new name.
    pub(crate) name: String,
    /// The old name.
    pub(crate) old: String,
    /// The rename answer: it goes after the edits of `willRenameFiles`, or alone when they do not come.
    pub(crate) edit: WorkspaceEdit,
}

/// A `workspace/executeCommand` in flight: the server computes its edit from the text it knew when
/// the command was sent, and that edit carries no document version. `versions` is each open
/// buffer's `Buffer::version` when the command was sent (refreshed for the buffers each edit of the command changed),
/// so an edit that arrives after the user typed in a buffer is refused rather than misplaced.
pub(crate) struct CommandGuard {
    pub(crate) seq: u64,
    pub(crate) server: String,
    pub(crate) versions: HashMap<BufferId, u64>,
}

/// A workspace edit with changes that need confirmation, behind `DialogId::LspConfirmEdit(seq)`.
pub(crate) struct PendingConfirm {
    pub(crate) seq: u64,
    pub(crate) edit: WorkspaceEdit,
    pub(crate) origin: EditOrigin,
    /// A code action's command and the server that runs it, after the edit.
    pub(crate) then: Option<(String, Command)>,
}

/// `workspace/symbol` requests for the Symbols palette (in `LspService`).
#[derive(Default)]
pub(crate) struct WsSymbols {
    /// The query last sent (trimmed); empty when none.
    pub query: String,
    /// Seq of that query (from `LspService::last_seq`).
    pub seq: u64,
    /// Its requests not answered yet: client name and request id.
    pub pending: Vec<(String, i64)>,
    /// The seq whose answers `entries` hold.
    pub entries_seq: u64,
    pub entries: Vec<SymbolEntry>,
}

/// A tree file operation waiting for the servers' `will*Files` answers, then applying their edits.
pub(crate) struct PendingFileOp {
    pub(crate) seq: u64,
    pub(crate) op: FsOp,
    pub(crate) is_dir: bool,
    /// Servers (client names) that have not answered yet.
    pub(crate) waiting: Vec<String>,
    /// Their edits with the server's name, in answer order; applied front first.
    pub(crate) edits: VecDeque<(String, WorkspaceEdit)>,
    /// An edit's disk steps are being written (`EditsApplied` pending).
    pub(crate) writing: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: Duration = Duration::from_millis(300);

    #[test]
    fn retries_back_off_and_stop() {
        let mut r = Retries::default();
        let b = BufferId::default();
        let ms = |n| Some(Duration::from_millis(n));
        assert_eq!([r.next(b, 1, BASE), r.next(b, 1, BASE), r.next(b, 1, BASE)], [ms(300), ms(600), ms(1200)]);
        assert_eq!(r.next(b, 1, BASE), None);
        assert_eq!(r.next(b, 2, BASE), ms(300));
        r.reset();
        assert_eq!(r.next(b, 2, BASE), ms(300));
    }

    #[test]
    fn padded_lines_pads_one_screen_and_clamps() {
        let rope = Rope::from_str(&"a\n".repeat(10));
        let at = |line: u32| lsp_types::Position::new(line, 0);
        let (lines, range) = padded_lines(&rope, &(4..6));
        assert_eq!((lines, range), (2..8, lsp_types::Range::new(at(2), at(8))));
        let (lines, range) = padded_lines(&rope, &(0..3));
        assert_eq!((lines, range), (0..6, lsp_types::Range::new(at(0), at(6))));
        let (lines, range) = padded_lines(&rope, &(7..10));
        assert_eq!(lines, 4..rope.len_lines());
        assert_eq!(range, lsp_types::Range::new(at(4), pos::position(&rope, rope.len_chars())));
    }

    #[test]
    fn debounce_settles_then_is_due_once() {
        let mut d = Debounce::<u8>::default();
        let t0 = Instant::now();
        assert!(d.settle(1, t0, BASE));
        assert!(!d.settle(1, t0 + BASE, BASE));
        assert!(!d.due(t0 + BASE / 2));
        assert!(d.due(t0 + BASE));
        d.finish();
        assert!(d.is_done() && !d.due(t0 + BASE * 2));
        assert!(d.settle(2, t0 + BASE * 2, BASE));
        assert!(!d.due(t0 + BASE * 2 + BASE / 2));
        assert!(d.due(t0 + BASE * 3));
    }

    #[test]
    fn retry_needs_a_not_ready_code_and_the_current_key() {
        let b = BufferId::default();
        let mut d = Debounce::<LinesKey>::default();
        let mut r = Retries::default();
        let t0 = Instant::now();
        d.settle((b, 1, 0..5), t0, BASE);
        d.finish();
        d.retry_not_ready(&mut r, -32603, b, 1, BASE, t0);
        d.retry_not_ready(&mut r, TIMED_OUT, b, 2, BASE, t0);
        assert!(!d.due(t0 + Duration::from_secs(10)));
        for ms in [300, 600, 1200] {
            d.retry_not_ready(&mut r, TIMED_OUT, b, 1, BASE, t0);
            assert!(!d.due(t0 + Duration::from_millis(ms - 1)), "{ms}");
            assert!(d.due(t0 + Duration::from_millis(ms)), "{ms}");
            d.finish();
        }
        d.retry_not_ready(&mut r, ResponseError::CONTENT_MODIFIED, b, 1, BASE, t0);
        assert!(!d.due(t0 + Duration::from_secs(10)));
    }

    // Catches `Retries::next` running before the key check in
    // `retry_not_ready`: a late answer for a stale version would restart the
    // count of the current version.
    #[test]
    fn a_stale_version_answer_keeps_the_retry_count() {
        let b = BufferId::default();
        let mut d = Debounce::<LinesKey>::default();
        let mut r = Retries::default();
        let t0 = Instant::now();
        let ms = Duration::from_millis;
        d.settle((b, 1, 0..5), t0, BASE);
        d.finish();
        d.retry_not_ready(&mut r, TIMED_OUT, b, 1, BASE, t0);
        assert!(!d.due(t0 + ms(299)));
        assert!(d.due(t0 + ms(300)));
        d.finish();
        d.retry_not_ready(&mut r, TIMED_OUT, b, 2, BASE, t0);
        assert!(!d.due(t0 + Duration::from_secs(10)));
        d.retry_not_ready(&mut r, TIMED_OUT, b, 1, BASE, t0);
        assert!(!d.due(t0 + ms(599)));
        assert!(d.due(t0 + ms(600)));
        d.finish();
        d.retry_not_ready(&mut r, TIMED_OUT, b, 1, BASE, t0);
        assert!(!d.due(t0 + ms(1199)));
        assert!(d.due(t0 + ms(1200)));
        d.finish();
        d.retry_not_ready(&mut r, TIMED_OUT, b, 2, BASE, t0);
        d.retry_not_ready(&mut r, TIMED_OUT, b, 1, BASE, t0);
        assert!(!d.due(t0 + Duration::from_secs(10)));
    }
}
