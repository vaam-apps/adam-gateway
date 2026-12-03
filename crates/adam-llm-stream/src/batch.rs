//! The flush rule (ADR-0058, amended 2026-11-30): the first token of a stream goes out at once; after that a
//! batch opens when its next delta arrives and flushes **50 ms later, whatever its size**. Sixteen deltas or
//! 8 KiB of text flush a batch early. A count never flushes alone: the time limit always applies.
//!
//! Pure. The caller passes `now` (a duration on its own monotonic clock) and arms one timer for
//! [`Batcher::deadline`]; with a paused clock a test checks the rule to the millisecond.

use core::time::Duration;

/// A batch flushes this long after it opened.
pub const MAX_WAIT: Duration = Duration::from_millis(50);
/// A batch flushes early at this many deltas (the measured setting: 16 tokens or 50 ms).
pub const MAX_BATCH_DELTAS: usize = 16;
/// A batch flushes early at this many bytes of text (a safety bound).
pub const MAX_BATCH_BYTES: usize = 8 * 1024;

/// A batch ready to write.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Flushed {
    /// The text, whole characters, in order.
    pub text: String,
    /// When the batch opened (when its first delta arrived).
    pub opened: Duration,
    /// When the flush was due: at once for the first token, `opened + 50 ms` for a batch, the moment of
    /// the 16th delta or of the 8 KiB for an early one, and the moment of the call for a forced flush.
    pub due: Duration,
}

impl Flushed {
    /// How long after it was due the flush ran, if `now` is when the write happened.
    #[must_use]
    pub fn lateness(&self, now: Duration) -> Duration {
        now.saturating_sub(self.due)
    }

    /// A batch flushed more than twice the limit after it opened counts in `llm_flush_late_total`.
    #[must_use]
    pub fn is_late(&self, now: Duration) -> bool {
        now.saturating_sub(self.opened) > MAX_WAIT * 2
    }
}

/// One kind of text (the answer's, or the reasoning's) under the rule.
#[derive(Debug, Default)]
pub struct Batcher {
    first_sent: bool,
    buf: String,
    deltas: usize,
    opened: Duration,
}

impl Batcher {
    /// A batcher that has seen nothing: its first delta goes out at once.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Take one text delta at `now`. Returns a flush when the delta, or the time since the batch opened,
    /// makes one due.
    pub fn push(&mut self, now: Duration, delta: &str) -> Option<Flushed> {
        if delta.is_empty() {
            return self.poll(now);
        }
        if !self.first_sent {
            self.first_sent = true;
            return Some(Flushed {
                text: delta.to_owned(),
                opened: now,
                due: now,
            });
        }
        // A batch whose deadline passed before this delta arrived goes first, so order and the limit hold.
        let late = self.poll(now);
        if late.is_some() {
            self.open(now, delta);
            return late;
        }
        if self.buf.is_empty() {
            self.opened = now;
        }
        self.buf.push_str(delta);
        self.deltas += 1;
        if self.deltas >= MAX_BATCH_DELTAS || self.buf.len() >= MAX_BATCH_BYTES {
            return self.take(now);
        }
        None
    }

    fn open(&mut self, now: Duration, delta: &str) {
        self.opened = now;
        self.buf.push_str(delta);
        self.deltas = 1;
    }

    /// When the open batch is due, if one is open. Arm one timer for it.
    #[must_use]
    pub fn deadline(&self) -> Option<Duration> {
        (!self.buf.is_empty()).then(|| self.opened + MAX_WAIT)
    }

    /// Flush the open batch if its deadline has passed at `now`.
    pub fn poll(&mut self, now: Duration) -> Option<Flushed> {
        let due = self.deadline()?;
        (now >= due).then(|| self.take_due(due))
    }

    /// Flush the open batch now: another kind of item must go out first, or the stream ends.
    pub fn flush(&mut self, now: Duration) -> Option<Flushed> {
        self.take(now)
    }

    fn take(&mut self, due: Duration) -> Option<Flushed> {
        if self.buf.is_empty() {
            return None;
        }
        Some(self.take_due(due))
    }

    fn take_due(&mut self, due: Duration) -> Flushed {
        self.deltas = 0;
        Flushed {
            text: core::mem::take(&mut self.buf),
            opened: self.opened,
            due,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn the_first_token_goes_at_once() {
        let mut b = Batcher::new();
        let f = b.push(ms(7), "Hel").expect("flush");
        assert_eq!(
            (f.text.as_str(), f.due, f.lateness(ms(7))),
            ("Hel", ms(7), ms(0))
        );
        assert_eq!(b.deadline(), None);
    }

    #[test]
    fn a_batch_flushes_fifty_ms_after_it_opened() {
        let mut b = Batcher::new();
        b.push(ms(0), "a");
        assert_eq!(b.push(ms(10), "b"), None);
        assert_eq!(b.push(ms(30), "c"), None);
        assert_eq!(b.deadline(), Some(ms(60)));
        assert_eq!(b.poll(ms(59)), None);
        let f = b.poll(ms(60)).expect("flush");
        assert_eq!((f.text.as_str(), f.opened, f.due), ("bc", ms(10), ms(60)));
        assert_eq!(b.deadline(), None);
    }

    #[test]
    fn sixteen_deltas_flush_early_but_never_alone() {
        let mut b = Batcher::new();
        b.push(ms(0), "x");
        for i in 0..15 {
            assert_eq!(b.push(ms(1 + i), "y"), None);
        }
        let f = b.push(ms(16), "y").expect("early flush");
        assert_eq!(f.text.len(), 16);
        assert_eq!(f.due, ms(16));
        // One delta after a long pause still waits no more than 50 ms.
        assert_eq!(b.push(ms(1000), "z"), None);
        assert_eq!(b.deadline(), Some(ms(1050)));
    }

    #[test]
    fn eight_kib_flush_early() {
        let mut b = Batcher::new();
        b.push(ms(0), "x");
        let f = b.push(ms(1), &"a".repeat(MAX_BATCH_BYTES)).expect("flush");
        assert_eq!(f.text.len(), MAX_BATCH_BYTES);
    }

    #[test]
    fn a_late_poll_is_reported_late() {
        let mut b = Batcher::new();
        b.push(ms(0), "a");
        b.push(ms(5), "b");
        let f = b.poll(ms(130)).expect("flush");
        assert_eq!(f.lateness(ms(130)), ms(75));
        assert!(f.is_late(ms(130)));
        assert!(!f.is_late(ms(105)));
    }

    #[test]
    fn a_delta_after_the_deadline_flushes_the_old_batch_first() {
        let mut b = Batcher::new();
        b.push(ms(0), "a");
        b.push(ms(5), "b");
        let f = b.push(ms(90), "c").expect("old batch");
        assert_eq!(f.text, "b");
        assert_eq!(b.deadline(), Some(ms(140)));
    }

    #[test]
    fn a_forced_flush_empties_the_batch() {
        let mut b = Batcher::new();
        b.push(ms(0), "a");
        b.push(ms(5), "b");
        assert_eq!(b.flush(ms(6)).map(|f| f.text), Some("b".to_owned()));
        assert_eq!(b.flush(ms(7)), None);
    }
}
