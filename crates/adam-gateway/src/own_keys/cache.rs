//! The key cache: a key lives in memory for at most [`MAX_TTL`], keyed by person, provider, vault id and version, and is wiped
//! when it ends or is forgotten.
//!
//! It holds the key and nothing else of a person.
//!
//! * An entry that ends is never served, and a timed [`KeyCache::sweep`] drops it even when nothing asks for it again.
//! * `forget` and `forget all` drop the entries at once and move a **generation**. A reader takes the generation before it
//!   reads the vault ([`KeyCache::begin`]) and gives it back to [`KeyCache::put`], which stores nothing when a forget came in
//!   between: a key that was read for a key that is gone is never kept.
//! * The vault id and the version are in the match, so a key of another vault id, or of a version that restarted at 1 after a
//!   delete, is never served for this one.
//!
//! Wiping is the drop of [`OwnKey`].

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Mutex;
use tokio::time::Instant;

use super::provider::OwnProvider;
use super::secret::OwnKey;

/// The longest a key stays in memory.
pub const MAX_TTL: Duration = Duration::from_secs(60);

/// How often the sweeper drops what has ended.
pub const SWEEP_EVERY: Duration = Duration::from_secs(5);

struct Held {
    vault_id: String,
    version: u64,
    until: Instant,
    key: Arc<OwnKey>,
}

#[derive(Default)]
struct Inner {
    held: HashMap<(String, OwnProvider), Held>,
    generation: u64,
}

/// The cache.
pub struct KeyCache {
    ttl: Duration,
    inner: Mutex<Inner>,
}

impl KeyCache {
    /// A cache whose entries live `ttl`, at most [`MAX_TTL`].
    #[must_use]
    pub fn new(ttl: Duration) -> Self {
        Self {
            ttl: ttl.min(MAX_TTL),
            inner: Mutex::new(Inner::default()),
        }
    }

    /// The generation a reader takes before it reads the vault.
    pub async fn begin(&self) -> u64 {
        self.inner.lock().await.generation
    }

    /// The key held for exactly this person, provider, vault id and version, when it has not ended.
    pub async fn get(
        &self,
        person: &str,
        provider: OwnProvider,
        vault_id: &str,
        version: u64,
    ) -> Option<Arc<OwnKey>> {
        let mut inner = self.inner.lock().await;
        let slot = (person.to_owned(), provider);
        match inner.held.get(&slot) {
            Some(entry)
                if entry.vault_id == vault_id
                    && entry.version == version
                    && entry.until > Instant::now() =>
            {
                Some(Arc::clone(&entry.key))
            }
            Some(_) => {
                inner.held.remove(&slot);
                None
            }
            None => None,
        }
    }

    /// Hold `key` for the ttl from now, unless a forget came in since `began` ([`Self::begin`]). `true` when it was kept.
    pub async fn put(
        &self,
        person: &str,
        provider: OwnProvider,
        vault_id: &str,
        version: u64,
        key: Arc<OwnKey>,
        began: u64,
    ) -> bool {
        let mut inner = self.inner.lock().await;
        if inner.generation != began {
            return false;
        }
        let now = Instant::now();
        inner.held.retain(|_, entry| entry.until > now);
        inner.held.insert(
            (person.to_owned(), provider),
            Held {
                vault_id: vault_id.to_owned(),
                version,
                until: now + self.ttl,
                key,
            },
        );
        true
    }

    /// Drop what has ended, and so wipe it.
    pub async fn sweep(&self) {
        let now = Instant::now();
        self.inner
            .lock()
            .await
            .held
            .retain(|_, entry| entry.until > now);
    }

    /// Drop the entry of one provider at once.
    pub async fn forget(&self, person: &str, provider: OwnProvider) {
        let mut inner = self.inner.lock().await;
        inner.generation += 1;
        inner.held.remove(&(person.to_owned(), provider));
    }

    /// Drop every entry of a person at once.
    pub async fn forget_person(&self, person: &str) {
        let mut inner = self.inner.lock().await;
        inner.generation += 1;
        inner.held.retain(|(p, _), _| p != person);
    }

    /// How many entries are held, ended ones included until they are swept (a test reads it).
    pub async fn len(&self) -> usize {
        self.inner.lock().await.held.len()
    }

    /// Whether nothing is held.
    pub async fn is_empty(&self) -> bool {
        self.len().await == 0
    }
}

/// Sweep `cache` every [`SWEEP_EVERY`] until nobody else holds it. Call it once, from the root.
pub fn spawn_sweeper(cache: &Arc<KeyCache>) {
    let weak = Arc::downgrade(cache);
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(SWEEP_EVERY).await;
            let Some(cache) = weak.upgrade() else {
                break;
            };
            cache.sweep().await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(text: &str) -> Arc<OwnKey> {
        Arc::new(OwnKey::new(text.to_owned()))
    }

    async fn hold(
        cache: &KeyCache,
        person: &str,
        provider: OwnProvider,
        version: u64,
        text: &str,
    ) -> bool {
        let began = cache.begin().await;
        cache
            .put(person, provider, "v", version, key(text), began)
            .await
    }

    #[tokio::test(start_paused = true)]
    async fn a_key_ends_at_its_time_and_never_after() {
        let cache = KeyCache::new(Duration::from_secs(600));
        hold(&cache, "a", OwnProvider::Openai, 1, "k").await;
        tokio::time::advance(Duration::from_secs(59)).await;
        assert!(cache.get("a", OwnProvider::Openai, "v", 1).await.is_some());
        tokio::time::advance(Duration::from_secs(2)).await;
        assert!(cache.get("a", OwnProvider::Openai, "v", 1).await.is_none());
        assert!(cache.is_empty().await);
    }

    #[tokio::test(start_paused = true)]
    async fn a_key_that_ended_is_dropped_with_no_access_at_all() {
        let cache = Arc::new(KeyCache::new(Duration::from_secs(60)));
        spawn_sweeper(&cache);
        hold(&cache, "a", OwnProvider::Openai, 1, "k").await;
        assert_eq!(cache.len().await, 1);
        tokio::time::sleep(Duration::from_secs(60) + SWEEP_EVERY + Duration::from_secs(1)).await;
        assert_eq!(cache.len().await, 0, "swept, never asked for again");
    }

    #[tokio::test]
    async fn another_version_vault_id_person_or_provider_gets_nothing() {
        let cache = KeyCache::new(Duration::from_secs(30));
        hold(&cache, "a", OwnProvider::Openai, 2, "k").await;
        assert!(cache.get("a", OwnProvider::Openai, "v", 1).await.is_none());
        hold(&cache, "a", OwnProvider::Openai, 2, "k").await;
        assert!(
            cache
                .get("a", OwnProvider::Openai, "other-vault-id", 2)
                .await
                .is_none()
        );
        hold(&cache, "a", OwnProvider::Openai, 2, "k").await;
        assert!(cache.get("b", OwnProvider::Openai, "v", 2).await.is_none());
        assert!(
            cache
                .get("a", OwnProvider::Anthropic, "v", 2)
                .await
                .is_none()
        );
        assert!(cache.get("a", OwnProvider::Openai, "v", 2).await.is_some());
    }

    #[tokio::test]
    async fn forget_drops_the_key_at_once() {
        let cache = KeyCache::new(Duration::from_secs(30));
        hold(&cache, "a", OwnProvider::Openai, 1, "k1").await;
        hold(&cache, "a", OwnProvider::Mistral, 1, "k2").await;
        hold(&cache, "b", OwnProvider::Openai, 1, "k3").await;
        cache.forget("a", OwnProvider::Openai).await;
        assert!(cache.get("a", OwnProvider::Openai, "v", 1).await.is_none());
        assert!(cache.get("a", OwnProvider::Mistral, "v", 1).await.is_some());
        cache.forget_person("a").await;
        assert!(cache.get("a", OwnProvider::Mistral, "v", 1).await.is_none());
        assert!(cache.get("b", OwnProvider::Openai, "v", 1).await.is_some());
    }

    #[tokio::test]
    async fn a_key_read_before_a_forget_is_never_kept_after_it() {
        let cache = KeyCache::new(Duration::from_secs(30));
        let began = cache.begin().await;
        // The vault is being read; the person is forgotten meanwhile, even for another provider.
        cache.forget("a", OwnProvider::Mistral).await;
        assert!(
            !cache
                .put("a", OwnProvider::Openai, "v", 1, key("k"), began)
                .await
        );
        assert!(cache.is_empty().await);
        let began = cache.begin().await;
        cache.forget_person("a").await;
        assert!(
            !cache
                .put("a", OwnProvider::Openai, "v", 1, key("k"), began)
                .await
        );
        assert!(cache.is_empty().await);
    }

    #[test]
    fn a_ttl_over_the_ceiling_is_the_ceiling() {
        assert_eq!(KeyCache::new(Duration::from_secs(3600)).ttl, MAX_TTL);
    }
}
