//! What the edge refuses without asking Redis again (ADR-0068, amended 2026-11-30).
//!
//! A [`Shed`] is a bounded set of keys, each remembered until a second of the injected [`crate::ports::Clock`]. It is not a
//! cache of records: it holds a refusal Redis gave moments ago, and nothing it holds can let a request through. Three uses:
//!
//! - an **unknown key id**, for `limits.unknownKeyCacheSecs`: a flood of one forged `kid` reaches Redis once per period;
//! - a **key** over its rate limit, until the end of the window it was counted in;
//! - an **address** over its rate limit, until the end of its window.
//!
//! The two limit entries are exact, not a guess: a window's counter only grows, so a bucket Redis found over its limit stays
//! over it until the window ends. The unknown-key entry is a guess with a short life: a key the identity provider seals within the
//! period is refused until the entry ends (at most `limits.unknownKeyCacheSecs`).
//!
//! The set is bounded (`max` entries). At the bound a new entry is dropped, never an old one, so a flood of distinct keys cannot
//! push a real entry out; expired entries are swept at most once a second. Only `tokio::sync` (ADR-0056).

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};

use tokio::sync::Mutex;

/// A bounded set of keys that expire.
#[derive(Clone, Debug)]
pub struct Shed {
    inner: Arc<Inner>,
}

#[derive(Debug)]
struct Inner {
    entries: Mutex<HashMap<Vec<u8>, i64>>,
    /// The size, readable without the lock: an empty set (the usual case) costs a load.
    len: AtomicUsize,
    last_sweep: AtomicI64,
    max: usize,
}

impl Shed {
    /// A set of at most `max` keys.
    #[must_use]
    pub fn new(max: usize) -> Self {
        Self {
            inner: Arc::new(Inner {
                entries: Mutex::new(HashMap::new()),
                len: AtomicUsize::new(0),
                last_sweep: AtomicI64::new(i64::MIN),
                max,
            }),
        }
    }

    /// Whether `key` is remembered at `now` (seconds). An entry is held while `now < until`.
    pub async fn contains(&self, key: &[u8], now: i64) -> bool {
        if self.inner.len.load(Ordering::Relaxed) == 0 {
            return false;
        }
        let mut entries = self.inner.entries.lock().await;
        match entries.get(key) {
            Some(&until) if now < until => true,
            Some(_) => {
                entries.remove(key);
                self.inner.len.store(entries.len(), Ordering::Relaxed);
                false
            }
            None => false,
        }
    }

    /// Remember `key` until second `until`. At the bound, and with nothing to sweep, the key is not remembered: it returns
    /// `false` and the caller asks Redis again.
    pub async fn insert(&self, key: &[u8], until: i64, now: i64) -> bool {
        if until <= now {
            return false;
        }
        let mut entries = self.inner.entries.lock().await;
        if entries.len() >= self.inner.max && !entries.contains_key(key) {
            if self.inner.last_sweep.load(Ordering::Relaxed) < now {
                self.inner.last_sweep.store(now, Ordering::Relaxed);
                entries.retain(|_, &mut u| now < u);
            }
            if entries.len() >= self.inner.max {
                self.inner.len.store(entries.len(), Ordering::Relaxed);
                return false;
            }
        }
        entries.insert(key.to_vec(), until);
        self.inner.len.store(entries.len(), Ordering::Relaxed);
        true
    }

    /// How many keys are held (expired ones included until they are met or swept).
    #[must_use]
    pub fn len(&self) -> usize {
        self.inner.len.load(Ordering::Relaxed)
    }

    /// Whether nothing is held.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::Shed;

    #[tokio::test]
    async fn an_entry_lives_until_its_second_and_no_longer() {
        let shed = Shed::new(4);
        assert!(!shed.contains(b"a", 100).await);
        assert!(shed.insert(b"a", 105, 100).await);
        assert!(shed.contains(b"a", 100).await);
        assert!(shed.contains(b"a", 104).await);
        assert!(!shed.contains(b"a", 105).await, "held while now < until");
        assert!(
            shed.is_empty(),
            "an expired entry is dropped when it is met"
        );
    }

    #[tokio::test]
    async fn a_full_set_refuses_new_keys_and_keeps_the_old_ones() {
        let shed = Shed::new(2);
        assert!(shed.insert(b"a", 200, 100).await);
        assert!(shed.insert(b"b", 200, 100).await);
        assert!(
            !shed.insert(b"c", 200, 100).await,
            "no room, nothing to sweep"
        );
        assert!(shed.contains(b"a", 100).await && shed.contains(b"b", 100).await);
        assert!(!shed.contains(b"c", 100).await);
        // the same key again is an update, not a new entry
        assert!(shed.insert(b"a", 220, 100).await);
        // once two entries have expired a new key fits
        assert!(shed.insert(b"c", 400, 250).await);
        assert_eq!(shed.len(), 1);
    }

    #[tokio::test]
    async fn the_sweep_runs_once_a_second_not_once_a_request() {
        let shed = Shed::new(1);
        assert!(shed.insert(b"a", 150, 100).await);
        // swept at 160 (a is gone), so b fits; then c is refused without another sweep at the same second
        assert!(shed.insert(b"b", 500, 160).await);
        assert!(!shed.insert(b"c", 500, 160).await);
    }
}
