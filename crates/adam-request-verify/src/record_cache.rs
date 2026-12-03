//! The short in-process memory of certificate records (ADR-0068, amended 2026-12-01).
//!
//! A request whose key id is kept here makes **one** Redis round trip instead of two: the edge knows the person before it
//! asks Redis anything, checks the signature in memory, and then asks one question in the person's slot (the replay claim,
//! both denylists and the key's rate count). This is the cache ADR-0034 B9 and ADR-0068 decision 4 ruled out, allowed back
//! under five rules:
//!
//! - **An entry is a verified record.** It is made only after the seal verified under the keys the verifier holds, and it is
//!   found only by the `kid` the seal was bound to.
//! - **Revocation is not delayed.** `deny:sub:{<sub>}` and `deny:{<sub>}:kid:<kid hex>` are read on every request, hit or
//!   not. The checks that follow the open (a published test key, the purpose, the validity window) run on every request too.
//! - **What a delay can hide.** A record that changed in Redis under one key id is served as it was for at most
//!   `limits.recordCacheSecs` (default 60). The identity provider writes `cert:{<kid>}` with `NX`, so a record is never replaced in
//!   place: only a delete followed by a new write changes it. The key id is the SHA-256 prefix of the certificate, so the
//!   public key and the validity do not change with it either way.
//! - **The seal keys are part of the cache.** A cache belongs to one [`crate::verify::Verifier`] and one list of seal keys. It
//!   is never shared by a clone that changes that list (`with_extra_seal_keys` starts an empty one), and the list is read once
//!   from `seal.publicKeysHex` at start. **Removing or rotating a key means restarting the edge**, which drops every entry.
//! - **Bounded.** At most `limits.recordCacheEntries` entries per process, each for `limits.recordCacheSecs`. Only a record
//!   whose seal verified is inserted, so a flood of forged or unknown key ids cannot fill it. At the bound a new entry is
//!   dropped, never an old one. The memory is per pod: each pod fills its own, and a restart empties it.
//!
//! Sixteen shards, by the first byte of the key id (random by construction), keep one lock off the whole hot path. Only
//! `tokio::sync` (ADR-0115).

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};

use tokio::sync::Mutex;

use crate::record::KeyRecord;

const SHARDS: usize = 16;

struct Entry {
    record: Arc<KeyRecord>,
    /// Held while `now < until` (seconds).
    until: i64,
}

#[derive(Default)]
struct Shard {
    entries: Mutex<HashMap<Vec<u8>, Entry>>,
    /// The size, readable without the lock: an empty shard costs a load.
    len: AtomicUsize,
    last_sweep: AtomicI64,
}

/// The cache of certificate records.
#[derive(Clone)]
pub struct RecordCache {
    shards: Arc<[Shard; SHARDS]>,
    /// Entries a shard holds at most; 0 turns the cache off.
    per_shard: usize,
    secs: i64,
}

impl RecordCache {
    /// At most `entries` records (rounded up to a multiple of 16), each for `secs`. `entries == 0` is a cache that holds nothing.
    #[must_use]
    pub fn new(entries: usize, secs: i64) -> Self {
        Self {
            shards: Arc::new(std::array::from_fn(|_| Shard {
                last_sweep: AtomicI64::new(i64::MIN),
                ..Shard::default()
            })),
            per_shard: entries.div_ceil(SHARDS),
            secs,
        }
    }

    fn shard(&self, kid: &[u8]) -> &Shard {
        &self.shards[usize::from(kid.first().copied().unwrap_or(0)) % SHARDS]
    }

    /// The record opened for `kid`, if it was opened here within `secs` seconds of `now`.
    pub async fn get(&self, kid: &[u8], now: i64) -> Option<Arc<KeyRecord>> {
        if self.per_shard == 0 {
            return None;
        }
        let shard = self.shard(kid);
        if shard.len.load(Ordering::Relaxed) == 0 {
            return None;
        }
        let mut entries = shard.entries.lock().await;
        match entries.get(kid) {
            Some(e) if now < e.until => Some(Arc::clone(&e.record)),
            Some(_) => {
                entries.remove(kid);
                shard.len.store(entries.len(), Ordering::Relaxed);
                None
            }
            None => None,
        }
    }

    /// Remember `record`, which was opened for `kid` just now. The caller has verified the seal.
    pub async fn put(&self, kid: &[u8], record: Arc<KeyRecord>, now: i64) {
        if self.per_shard == 0 {
            return;
        }
        let shard = self.shard(kid);
        let mut entries = shard.entries.lock().await;
        if entries.len() >= self.per_shard && !entries.contains_key(kid) {
            if shard.last_sweep.load(Ordering::Relaxed) < now {
                shard.last_sweep.store(now, Ordering::Relaxed);
                entries.retain(|_, e| now < e.until);
            }
            if entries.len() >= self.per_shard {
                shard.len.store(entries.len(), Ordering::Relaxed);
                return;
            }
        }
        entries.insert(
            kid.to_vec(),
            Entry {
                record,
                until: now.saturating_add(self.secs),
            },
        );
        shard.len.store(entries.len(), Ordering::Relaxed);
    }

    /// How many entries are held (expired ones included until they are met or swept).
    #[must_use]
    pub fn len(&self) -> usize {
        self.shards
            .iter()
            .map(|s| s.len.load(Ordering::Relaxed))
            .sum()
    }

    /// Whether nothing is held.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cose::Key;

    fn rec(sub: &str) -> Arc<KeyRecord> {
        Arc::new(KeyRecord {
            key: Key {
                ed25519: true,
                public: vec![1; 32],
            },
            sub: sub.to_owned(),
            device: String::new(),
            kind: String::new(),
            purpose: 3,
            issuer_class: 1,
            not_before: 0,
            not_after: 10,
        })
    }

    #[tokio::test]
    async fn a_hit_needs_the_same_kid() {
        let c = RecordCache::new(32, 60);
        c.put(b"k1", rec("a"), 100).await;
        assert!(c.get(b"k1", 101).await.is_some());
        assert!(c.get(b"k2", 101).await.is_none());
    }

    #[tokio::test]
    async fn an_entry_ends_at_its_ttl_and_is_replaced_by_a_new_record() {
        let c = RecordCache::new(32, 60);
        c.put(b"k1", rec("a"), 100).await;
        assert!(c.get(b"k1", 159).await.is_some());
        assert!(c.get(b"k1", 160).await.is_none());
        assert!(c.is_empty());
        c.put(b"k1", rec("a"), 200).await;
        c.put(b"k1", rec("b"), 201).await;
        assert_eq!(c.get(b"k1", 202).await.unwrap().sub, "b");
    }

    #[tokio::test]
    async fn the_bound_drops_new_entries_and_never_old_ones() {
        let c = RecordCache::new(16, 60); // one entry a shard
        c.put(&[0, 1], rec("old"), 100).await;
        c.put(&[0, 2], rec("new"), 101).await; // same shard (first byte 0)
        assert!(c.get(&[0, 1], 102).await.is_some());
        assert!(c.get(&[0, 2], 102).await.is_none());
        // once the old one has expired, a new one takes its place
        c.put(&[0, 2], rec("new"), 200).await;
        assert!(c.get(&[0, 2], 201).await.is_some());
        assert_eq!(c.len(), 1);
    }

    #[tokio::test]
    async fn zero_entries_is_off() {
        let c = RecordCache::new(0, 60);
        c.put(b"k1", rec("a"), 100).await;
        assert!(c.get(b"k1", 101).await.is_none());
        assert!(c.is_empty());
    }
}
