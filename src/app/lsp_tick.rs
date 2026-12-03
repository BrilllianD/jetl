//! What the tick-driven LSP features share: the per-feature debounce
//! ([`Debounce`]), the visible range plus one screen ([`padded_lines`]), the
//! not-ready retry ([`Retries`], [`Debounce::retry_not_ready`]) and the cancel
//! of a request in flight ([`App::cancel_inflight`]). The delays and the keys
//! stay in each feature.

use std::ops::Range;
use std::time::{Duration, Instant};

use ropey::Rope;

use super::App;
use super::lsp::Inflight;
use crate::editor::buffer::BufferId;
use crate::lsp::pos;
use crate::lsp::transport::ResponseError;

/// The error code jetl gives a request that got no answer in time
/// (`lsp::client`).
pub(super) const TIMED_OUT: i64 = -32803;

/// Most retries of one request kind after a not-ready answer, per buffer
/// version.
pub(super) const MAX_RETRIES: u32 = 3;

/// Retries of one request kind after a not-ready answer, per buffer version.
#[derive(Debug, Default)]
pub(super) struct Retries {
    at: Option<(BufferId, u64)>,
    count: u32,
}

impl Retries {
    /// A not-ready failure for `buffer` at `version`: the wait before asking
    /// again (`base * 2^(n-1)` for retry n), or `None` once [`MAX_RETRIES`]
    /// are used. Another (buffer, version) starts the count over.
    pub(super) fn next(&mut self, buffer: BufferId, version: u64, base: Duration) -> Option<Duration> {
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
    pub(super) fn reset(&mut self) {
        *self = Self::default();
    }
}

/// Buffer, `Buffer::version`, visible lines.
pub(super) type LinesKey = (BufferId, u64, Range<usize>);

/// The debounce of one tick feature: the key, when it last changed, how long
/// it must hold, and whether the request for it was made (or found pointless).
#[derive(Debug)]
pub(super) struct Debounce<K> {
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
    pub(super) fn settle(&mut self, key: K, now: Instant, delay: Duration) -> bool {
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
    pub(super) fn due(&self, now: Instant) -> bool {
        !self.done && self.since.is_some_and(|s| now >= s + self.wait)
    }

    /// The request for the key was made (or found pointless).
    pub(super) fn finish(&mut self) {
        self.done = true;
    }

    /// Whether [`Self::finish`] ran for the current key.
    #[cfg(test)]
    pub(super) fn is_done(&self) -> bool {
        self.done
    }

    /// Forget the key: the next tick starts the debounce over.
    pub(super) fn forget(&mut self) {
        self.key = None;
        self.done = false;
    }
}

impl Debounce<LinesKey> {
    /// An error answer for (`buffer`, `version`): when it is a not-ready one
    /// for the current key and retries are left, ask again after the
    /// back-off.
    pub(super) fn retry_not_ready(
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
pub(super) fn padded_lines(rope: &Rope, visible: &Range<usize>) -> (Range<usize>, lsp_types::Range) {
    let h = visible.len();
    let lo = visible.start.saturating_sub(h);
    let hi = (visible.end + h).min(rope.len_lines());
    let start = pos::position(rope, rope.line_to_char(lo));
    let end = pos::position(rope, if hi < rope.len_lines() { rope.line_to_char(hi) } else { rope.len_chars() });
    (lo..hi, lsp_types::Range::new(start, end))
}

impl App {
    /// Cancel a request in flight at its server.
    pub(super) fn cancel_inflight(&self, req: Inflight) {
        if let Some(c) = self.lsp.clients.get(&req.server) {
            c.cancel(req.id);
        }
    }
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
}
