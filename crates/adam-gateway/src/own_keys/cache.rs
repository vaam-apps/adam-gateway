//! The key cache: a key lives in memory for at most [`MAX_TTL`], keyed by person and provider with its version, and is wiped
//! when it ends or is forgotten.
//!
//! It holds the key and nothing else of a person. A new version, a cap change, `forget` and `forget all` drop the entry at
//! once. An entry that outlives its time is never served: it is dropped on the next look, and wiping is the drop of
//! [`OwnKey`].

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Mutex;
use tokio::time::Instant;

use super::provider::OwnProvider;
use super::secret::OwnKey;

/// The longest a key stays in memory.
pub const MAX_TTL: Duration = Duration::from_secs(60);

struct Held {
    version: u64,
    until: Instant,
    key: Arc<OwnKey>,
}

/// The cache.
pub struct KeyCache {
    ttl: Duration,
    held: Mutex<HashMap<(String, OwnProvider), Held>>,
}

impl KeyCache {
    /// A cache whose entries live `ttl`, at most [`MAX_TTL`].
    #[must_use]
    pub fn new(ttl: Duration) -> Self {
        Self {
            ttl: ttl.min(MAX_TTL),
            held: Mutex::new(HashMap::new()),
        }
    }

    /// The key held for `person` and `provider` at exactly `version`, when it has not ended.
    pub async fn get(
        &self,
        person: &str,
        provider: OwnProvider,
        version: u64,
    ) -> Option<Arc<OwnKey>> {
        let mut held = self.held.lock().await;
        let slot = (person.to_owned(), provider);
        match held.get(&slot) {
            Some(entry) if entry.version == version && entry.until > Instant::now() => {
                Some(Arc::clone(&entry.key))
            }
            Some(_) => {
                held.remove(&slot);
                None
            }
            None => None,
        }
    }

    /// Hold `key` for `ttl` from now. It replaces any earlier entry.
    pub async fn put(&self, person: &str, provider: OwnProvider, version: u64, key: Arc<OwnKey>) {
        let mut held = self.held.lock().await;
        let now = Instant::now();
        held.retain(|_, entry| entry.until > now);
        held.insert(
            (person.to_owned(), provider),
            Held {
                version,
                until: now + self.ttl,
                key,
            },
        );
    }

    /// Drop the entry of one provider at once.
    pub async fn forget(&self, person: &str, provider: OwnProvider) {
        self.held
            .lock()
            .await
            .remove(&(person.to_owned(), provider));
    }

    /// Drop every entry of a person at once.
    pub async fn forget_person(&self, person: &str) {
        self.held.lock().await.retain(|(p, _), _| p != person);
    }

    /// How many entries are held (a test reads it).
    pub async fn len(&self) -> usize {
        self.held.lock().await.len()
    }

    /// Whether nothing is held.
    pub async fn is_empty(&self) -> bool {
        self.len().await == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(text: &str) -> Arc<OwnKey> {
        Arc::new(OwnKey::new(text.to_owned()))
    }

    #[tokio::test(start_paused = true)]
    async fn a_key_ends_at_its_time_and_never_after() {
        let cache = KeyCache::new(Duration::from_secs(600));
        cache.put("a", OwnProvider::Openai, 1, key("k")).await;
        tokio::time::advance(Duration::from_secs(59)).await;
        assert!(cache.get("a", OwnProvider::Openai, 1).await.is_some());
        tokio::time::advance(Duration::from_secs(2)).await;
        assert!(cache.get("a", OwnProvider::Openai, 1).await.is_none());
        assert!(cache.is_empty().await);
    }

    #[tokio::test]
    async fn another_version_or_person_or_provider_gets_nothing() {
        let cache = KeyCache::new(Duration::from_secs(30));
        cache.put("a", OwnProvider::Openai, 2, key("k")).await;
        assert!(cache.get("a", OwnProvider::Openai, 1).await.is_none());
        cache.put("a", OwnProvider::Openai, 2, key("k")).await;
        assert!(cache.get("b", OwnProvider::Openai, 2).await.is_none());
        assert!(cache.get("a", OwnProvider::Anthropic, 2).await.is_none());
        assert!(cache.get("a", OwnProvider::Openai, 2).await.is_some());
    }

    #[tokio::test]
    async fn forget_drops_the_key_at_once() {
        let cache = KeyCache::new(Duration::from_secs(30));
        cache.put("a", OwnProvider::Openai, 1, key("k1")).await;
        cache.put("a", OwnProvider::Mistral, 1, key("k2")).await;
        cache.put("b", OwnProvider::Openai, 1, key("k3")).await;
        cache.forget("a", OwnProvider::Openai).await;
        assert!(cache.get("a", OwnProvider::Openai, 1).await.is_none());
        assert!(cache.get("a", OwnProvider::Mistral, 1).await.is_some());
        cache.forget_person("a").await;
        assert!(cache.get("a", OwnProvider::Mistral, 1).await.is_none());
        assert!(cache.get("b", OwnProvider::Openai, 1).await.is_some());
    }

    #[test]
    fn a_ttl_over_the_ceiling_is_the_ceiling() {
        assert_eq!(KeyCache::new(Duration::from_secs(3600)).ttl, MAX_TTL);
    }
}
