//! A cache of the bytes of a person's files, in front of a [`FileSource`] (ADR-AG-0009, amended by the owner's row 667).
//!
//! A conversation names the same files on each turn, and a model chain replays stored ids. Without a cache each turn would read
//! every file from the store again. [`CachedFileSource`] keeps what the store gave, per replica:
//!
//! - **By account and id.** The key holds the caller's account, so a hit is only ever the caller's own file: the cache cannot
//!   answer another account's id, and the store's own ownership check (the port) is not skipped for a miss.
//! - **For [`CACHE_TTL`]** (10 minutes), so a file of a deleted thread stops answering within that time.
//! - **At most [`CACHE_BYTES`]** (128 MiB) in all. The oldest entries leave first.
//! - **Only successes.** A refusal is never cached, so a file uploaded a moment after a miss is found.
//!
//! The hash was checked by the adapter before the bytes came here, so the cache holds only bytes that match their id.

use std::collections::{HashMap, VecDeque};
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::Mutex;
use tokio::time::Instant;

use crate::file_source::{FileSource, FileSourceError, StoredFile};
use crate::identity::Caller;

/// How long an entry answers.
pub const CACHE_TTL: Duration = Duration::from_secs(10 * 60);
/// The most bytes the cache holds, files only.
pub const CACHE_BYTES: usize = 128 * 1024 * 1024;

#[derive(Debug, Default)]
struct Entries {
    map: HashMap<String, (Instant, StoredFile)>,
    /// Keys in the order they were stored, oldest first.
    order: VecDeque<String>,
    bytes: usize,
}

impl Entries {
    fn remove(&mut self, key: &str) {
        if let Some((_, file)) = self.map.remove(key) {
            self.bytes -= file.bytes.len();
        }
        self.order.retain(|k| k != key);
    }
}

/// A [`FileSource`] that remembers what the one under it answered.
#[derive(Debug)]
pub struct CachedFileSource<S> {
    inner: S,
    ttl: Duration,
    capacity: usize,
    entries: Mutex<Entries>,
}

impl<S: FileSource> CachedFileSource<S> {
    /// A cache of [`CACHE_BYTES`] and [`CACHE_TTL`] over `inner`.
    pub fn new(inner: S) -> Self {
        Self::with_limits(inner, CACHE_TTL, CACHE_BYTES)
    }

    /// A cache with these limits, for a test.
    pub fn with_limits(inner: S, ttl: Duration, capacity: usize) -> Self {
        CachedFileSource {
            inner,
            ttl,
            capacity,
            entries: Mutex::new(Entries::default()),
        }
    }

    /// How many bytes the cache holds now.
    pub async fn held_bytes(&self) -> usize {
        self.entries.lock().await.bytes
    }
}

fn key_of(caller: &Caller, file_id: &str) -> String {
    // An account id has no NUL: it is at most 128 characters of letters, digits and `_ . : @ -`.
    format!("{}\0{file_id}", caller.account_id)
}

#[async_trait]
impl<S: FileSource> FileSource for CachedFileSource<S> {
    async fn fetch(
        &self,
        caller: &Caller,
        file_id: &str,
        max_bytes: usize,
    ) -> Result<StoredFile, FileSourceError> {
        let key = key_of(caller, file_id);
        {
            let mut entries = self.entries.lock().await;
            let hit = entries
                .map
                .get(&key)
                .map(|(at, file)| (at.elapsed() < self.ttl, file.clone()));
            match hit {
                Some((true, file)) => {
                    return if file.bytes.len() > max_bytes {
                        Err(FileSourceError::TooLarge)
                    } else {
                        Ok(file)
                    };
                }
                Some((false, _)) => entries.remove(&key),
                None => {}
            }
        }
        let file = self.inner.fetch(caller, file_id, max_bytes).await?;
        if file.bytes.len() <= self.capacity {
            let mut entries = self.entries.lock().await;
            entries.remove(&key);
            while entries.bytes + file.bytes.len() > self.capacity {
                let Some(oldest) = entries.order.pop_front() else {
                    break;
                };
                entries.remove(&oldest);
            }
            entries.bytes += file.bytes.len();
            entries.order.push_back(key.clone());
            entries.map.insert(key, (Instant::now(), file.clone()));
        }
        Ok(file)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_source_conformance;
    use crate::testkit::{FakeFileSource, caller};
    use bytes::Bytes;

    fn file(text: &'static [u8]) -> StoredFile {
        StoredFile {
            bytes: Bytes::from_static(text),
            media_type: "text/plain".into(),
            name: None,
        }
    }

    fn cached() -> CachedFileSource<FakeFileSource> {
        CachedFileSource::new(FakeFileSource::new(vec![(
            "acct-a",
            "file-1",
            file(b"hello"),
        )]))
    }

    file_source_conformance!(
        the_cache_conforms,
        source = cached(),
        owner = "acct-a",
        id = "file-1",
        other = "acct-b",
        missing = "file-9",
        bytes = b"hello",
    );

    #[tokio::test(start_paused = true)]
    async fn a_second_read_comes_from_the_cache_until_the_ttl() {
        let source = cached();
        let who = caller("acct-a");
        source.fetch(&who, "file-1", 100).await.unwrap();
        source.fetch(&who, "file-1", 100).await.unwrap();
        assert_eq!(source.inner.asked().await.len(), 1);
        tokio::time::advance(CACHE_TTL + Duration::from_secs(1)).await;
        source.fetch(&who, "file-1", 100).await.unwrap();
        assert_eq!(source.inner.asked().await.len(), 2);
    }

    #[tokio::test]
    async fn another_accounts_hit_is_not_possible() {
        let source = cached();
        source
            .fetch(&caller("acct-a"), "file-1", 100)
            .await
            .unwrap();
        // The owner's entry is warm; account b still asks the store, which says NotFound.
        assert_eq!(
            source.fetch(&caller("acct-b"), "file-1", 100).await,
            Err(FileSourceError::NotFound)
        );
        assert_eq!(source.inner.asked().await.len(), 2);
    }

    #[tokio::test]
    async fn a_hit_still_honours_the_callers_limit() {
        let source = cached();
        let who = caller("acct-a");
        source.fetch(&who, "file-1", 100).await.unwrap();
        assert_eq!(
            source.fetch(&who, "file-1", 4).await,
            Err(FileSourceError::TooLarge)
        );
    }

    #[tokio::test]
    async fn a_refusal_is_not_cached() {
        let source = cached();
        let who = caller("acct-a");
        assert!(source.fetch(&who, "file-9", 100).await.is_err());
        assert!(source.fetch(&who, "file-9", 100).await.is_err());
        assert_eq!(source.inner.asked().await.len(), 2);
    }

    #[tokio::test]
    async fn the_oldest_entries_leave_when_the_cache_is_full() {
        let inner = FakeFileSource::new(vec![
            ("a", "f1", file(b"1111")),
            ("a", "f2", file(b"2222")),
            ("a", "f3", file(b"3333")),
        ]);
        let source = CachedFileSource::with_limits(inner, CACHE_TTL, 8);
        let who = caller("a");
        for id in ["f1", "f2", "f3"] {
            source.fetch(&who, id, 100).await.unwrap();
        }
        assert_eq!(source.held_bytes().await, 8);
        // f1 left: it is read again; f3 did not.
        source.fetch(&who, "f3", 100).await.unwrap();
        assert_eq!(source.inner.asked().await.len(), 3);
        source.fetch(&who, "f1", 100).await.unwrap();
        assert_eq!(source.inner.asked().await.len(), 4);
    }
}
