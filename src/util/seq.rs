//! Request ordering for background loads: a source issues seqs, an answer is
//! checked against them on arrival.

use std::sync::atomic::{AtomicU64, Ordering};

/// Issues request seqs: use one per kind of load; the first `next()` is 1.
#[derive(Debug)]
pub struct SeqSource(AtomicU64);

impl SeqSource {
    pub const fn new() -> Self {
        Self(AtomicU64::new(0))
    }

    /// Seq for a new request.
    pub fn next(&self) -> u64 {
        self.0.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Seq of the latest request issued (0 before any).
    pub fn current(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
}

impl Default for SeqSource {
    fn default() -> Self {
        Self::new()
    }
}

/// Newest only: use where just the latest request's answer may apply.
pub fn is_newest(seq: u64, newest: u64) -> bool {
    seq == newest
}

/// Newer than the last applied: use where any answer newer than the last applied one may apply.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Applied(u64);

impl Applied {
    /// True and remembers `seq` when it is newer than the last accepted one.
    pub fn accept(&mut self, seq: u64) -> bool {
        if seq > self.0 {
            self.0 = seq;
            true
        } else {
            false
        }
    }

    /// Last accepted seq (0 before any).
    #[cfg(test)]
    pub fn get(self) -> u64 {
        self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_starts_at_zero_and_counts_from_one() {
        let s = SeqSource::new();
        assert_eq!(s.current(), 0);
        assert_eq!(s.next(), 1);
        assert_eq!(s.next(), 2);
        assert_eq!(s.current(), 2);
    }

    #[test]
    fn is_newest_only_matches_the_latest() {
        assert!(is_newest(2, 2));
        assert!(!is_newest(1, 2));
        assert!(!is_newest(3, 2));
    }

    #[test]
    fn applied_accepts_only_newer() {
        let mut a = Applied::default();
        assert!(a.accept(2));
        assert_eq!(a.get(), 2);
        assert!(!a.accept(2));
        assert!(!a.accept(1));
        assert_eq!(a.get(), 2);
        assert!(a.accept(5));
    }
}
