//! The person's directory: for each person and provider, the vault id, the version, the models, the state, the cap and the
//! last use. It never holds a key. It also holds the day's token counter and the month's meter of what was served.
//!
//! A store that does not answer is [`StoreError`], and nothing reads that as an answer: an unreadable cap is never "no cap", and
//! an unreadable entry is never "no key".

use std::collections::BTreeMap;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

use super::name::OwnModel;
use super::provider::OwnProvider;

/// The store did not answer. Carries nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("the own-key store did not answer")]
pub struct StoreError;

/// Whether the key is usable.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum KeyState {
    /// The key passed its check and the provider has not refused it since.
    Ready,
    /// The provider said 401: no call is made until a new key passes its check.
    Refused,
}

/// What the gateway holds about one key. No key is in it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirEntry {
    /// The opaque id of the person in the vault.
    pub vault_id: String,
    /// The vault version that serves.
    pub version: u64,
    /// The models the key can use.
    #[serde(with = "models")]
    pub models: Vec<OwnModel>,
    /// The state.
    pub state: KeyState,
    /// The daily token cap, or none.
    pub cap: Option<u64>,
    /// The last use, unix seconds.
    pub last_used_at: Option<i64>,
}

mod models {
    use super::OwnModel;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    #[derive(Serialize, Deserialize)]
    struct Row {
        name: String,
        id: String,
        label: String,
    }

    pub fn serialize<S: Serializer>(models: &[OwnModel], s: S) -> Result<S::Ok, S::Error> {
        models
            .iter()
            .map(|m| Row {
                name: m.name.clone(),
                id: m.id.clone(),
                label: m.label.clone(),
            })
            .collect::<Vec<_>>()
            .serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<OwnModel>, D::Error> {
        Ok(Vec::<Row>::deserialize(d)?
            .into_iter()
            .map(|r| OwnModel {
                name: r.name,
                id: r.id,
                label: r.label,
            })
            .collect())
    }
}

/// The directory port.
#[async_trait]
pub trait OwnKeyDirectory: Send + Sync {
    /// The entry of one person and provider.
    async fn get(
        &self,
        person: &str,
        provider: OwnProvider,
    ) -> Result<Option<DirEntry>, StoreError>;
    /// Every provider the person holds, in the order of [`OwnProvider::ALL`].
    async fn all(&self, person: &str) -> Result<Vec<(OwnProvider, DirEntry)>, StoreError>;
    /// Write the entry.
    async fn put(
        &self,
        person: &str,
        provider: OwnProvider,
        entry: &DirEntry,
    ) -> Result<(), StoreError>;
    /// Set the cap. `false` when the person holds no key for the provider.
    async fn set_cap(
        &self,
        person: &str,
        provider: OwnProvider,
        cap: Option<u64>,
    ) -> Result<bool, StoreError>;
    /// Set the state. `false` when the person holds no key for the provider.
    async fn set_state(
        &self,
        person: &str,
        provider: OwnProvider,
        state: KeyState,
    ) -> Result<bool, StoreError>;
    /// Record a use at `at` (unix seconds); never moves it back.
    async fn touch(&self, person: &str, provider: OwnProvider, at: i64) -> Result<(), StoreError>;
    /// Drop the entry, the cap and the day's counter of one provider (`day` is today's `YYYYMMDD`).
    async fn remove(
        &self,
        person: &str,
        provider: OwnProvider,
        day: &str,
    ) -> Result<(), StoreError>;
    /// Drop everything of a person: every entry, cap and counter, and the monthly meters.
    async fn remove_person(&self, person: &str, day: &str) -> Result<(), StoreError>;
    /// Add the tokens a call used to the day's counter and to the month's meter of the model `name`.
    async fn add_tokens(
        &self,
        person: &str,
        provider: OwnProvider,
        name: &str,
        day: &str,
        month: &str,
        tokens: u64,
    ) -> Result<(), StoreError>;
    /// The tokens counted today on one key.
    async fn day_tokens(
        &self,
        person: &str,
        provider: OwnProvider,
        day: &str,
    ) -> Result<u64, StoreError>;
    /// The tokens served on the person's keys in `month`, by chat name.
    async fn served(&self, person: &str, month: &str) -> Result<BTreeMap<String, u64>, StoreError>;
}

/// The directory in memory: for the tests, and for a deployment with one replica and no Redis (development only).
#[derive(Default)]
pub struct MemoryDirectory {
    inner: Mutex<MemoryInner>,
    down: std::sync::atomic::AtomicBool,
}

#[derive(Default)]
struct MemoryInner {
    entries: BTreeMap<(String, OwnProvider), DirEntry>,
    day: BTreeMap<(String, OwnProvider, String), u64>,
    month: BTreeMap<(String, String), BTreeMap<String, u64>>,
}

impl MemoryDirectory {
    /// An empty directory.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Make every call fail as if the store were down.
    pub fn set_down(&self, down: bool) {
        self.down.store(down, std::sync::atomic::Ordering::SeqCst);
    }

    fn check(&self) -> Result<(), StoreError> {
        if self.down.load(std::sync::atomic::Ordering::SeqCst) {
            Err(StoreError)
        } else {
            Ok(())
        }
    }

    /// Everything held for a person, as text: a test searches it for what must not be there.
    pub async fn dump(&self, person: &str) -> String {
        let inner = self.inner.lock().await;
        let entries: Vec<_> = inner
            .entries
            .iter()
            .filter(|((p, _), _)| p == person)
            .map(|(_, e)| format!("{e:?}"))
            .collect();
        format!(
            "{entries:?} {:?} {:?}",
            inner
                .day
                .iter()
                .filter(|((p, _, _), _)| p == person)
                .collect::<Vec<_>>(),
            inner
                .month
                .iter()
                .filter(|((p, _), _)| p == person)
                .collect::<Vec<_>>()
        )
    }
}

#[async_trait]
impl OwnKeyDirectory for MemoryDirectory {
    async fn get(
        &self,
        person: &str,
        provider: OwnProvider,
    ) -> Result<Option<DirEntry>, StoreError> {
        self.check()?;
        Ok(self
            .inner
            .lock()
            .await
            .entries
            .get(&(person.to_owned(), provider))
            .cloned())
    }

    async fn all(&self, person: &str) -> Result<Vec<(OwnProvider, DirEntry)>, StoreError> {
        self.check()?;
        let inner = self.inner.lock().await;
        Ok(OwnProvider::ALL
            .into_iter()
            .filter_map(|p| {
                inner
                    .entries
                    .get(&(person.to_owned(), p))
                    .map(|e| (p, e.clone()))
            })
            .collect())
    }

    async fn put(
        &self,
        person: &str,
        provider: OwnProvider,
        entry: &DirEntry,
    ) -> Result<(), StoreError> {
        self.check()?;
        self.inner
            .lock()
            .await
            .entries
            .insert((person.to_owned(), provider), entry.clone());
        Ok(())
    }

    async fn set_cap(
        &self,
        person: &str,
        provider: OwnProvider,
        cap: Option<u64>,
    ) -> Result<bool, StoreError> {
        self.check()?;
        let mut inner = self.inner.lock().await;
        Ok(inner
            .entries
            .get_mut(&(person.to_owned(), provider))
            .map(|e| e.cap = cap)
            .is_some())
    }

    async fn set_state(
        &self,
        person: &str,
        provider: OwnProvider,
        state: KeyState,
    ) -> Result<bool, StoreError> {
        self.check()?;
        let mut inner = self.inner.lock().await;
        Ok(inner
            .entries
            .get_mut(&(person.to_owned(), provider))
            .map(|e| e.state = state)
            .is_some())
    }

    async fn touch(&self, person: &str, provider: OwnProvider, at: i64) -> Result<(), StoreError> {
        self.check()?;
        if let Some(e) = self
            .inner
            .lock()
            .await
            .entries
            .get_mut(&(person.to_owned(), provider))
        {
            e.last_used_at = Some(e.last_used_at.map_or(at, |old| old.max(at)));
        }
        Ok(())
    }

    async fn remove(
        &self,
        person: &str,
        provider: OwnProvider,
        day: &str,
    ) -> Result<(), StoreError> {
        self.check()?;
        let mut inner = self.inner.lock().await;
        inner.entries.remove(&(person.to_owned(), provider));
        inner
            .day
            .remove(&(person.to_owned(), provider, day.to_owned()));
        Ok(())
    }

    async fn remove_person(&self, person: &str, _day: &str) -> Result<(), StoreError> {
        self.check()?;
        let mut inner = self.inner.lock().await;
        inner.entries.retain(|(p, _), _| p != person);
        inner.day.retain(|(p, _, _), _| p != person);
        inner.month.retain(|(p, _), _| p != person);
        Ok(())
    }

    async fn add_tokens(
        &self,
        person: &str,
        provider: OwnProvider,
        name: &str,
        day: &str,
        month: &str,
        tokens: u64,
    ) -> Result<(), StoreError> {
        self.check()?;
        let mut inner = self.inner.lock().await;
        *inner
            .day
            .entry((person.to_owned(), provider, day.to_owned()))
            .or_default() += tokens;
        *inner
            .month
            .entry((person.to_owned(), month.to_owned()))
            .or_default()
            .entry(name.to_owned())
            .or_default() += tokens;
        Ok(())
    }

    async fn day_tokens(
        &self,
        person: &str,
        provider: OwnProvider,
        day: &str,
    ) -> Result<u64, StoreError> {
        self.check()?;
        Ok(*self
            .inner
            .lock()
            .await
            .day
            .get(&(person.to_owned(), provider, day.to_owned()))
            .unwrap_or(&0))
    }

    async fn served(&self, person: &str, month: &str) -> Result<BTreeMap<String, u64>, StoreError> {
        self.check()?;
        Ok(self
            .inner
            .lock()
            .await
            .month
            .get(&(person.to_owned(), month.to_owned()))
            .cloned()
            .unwrap_or_default())
    }
}

/// The directory in the gateway's Redis. No key is ever written: only the entry, the counters and the meter.
///
/// | Key | Value |
/// |---|---|
/// | `<p>own:{<person>}:k:<provider>` | the entry as JSON, no expiry |
/// | `<p>own:{<person>}:d:<provider>:<YYYYMMDD>` | `INCRBY`, expires after two days |
/// | `<p>own:{<person>}:m:<YYYY-MM>` | a hash, chat name to tokens, no expiry |
/// | `<p>own:{<person>}:ms` | a set of the months that have a meter, so `forget all` finds them |
///
/// The braces are hash tags: everything of a person is in one slot on a cluster.
pub struct RedisDirectory {
    store: std::sync::Arc<crate::redis_store::RedisStore>,
    prefix: String,
}

impl RedisDirectory {
    /// The directory over `store`, its keys under `prefix`.
    #[must_use]
    pub fn new(store: std::sync::Arc<crate::redis_store::RedisStore>, prefix: &str) -> Self {
        Self {
            store,
            prefix: prefix.to_owned(),
        }
    }

    fn entry_key(&self, person: &str, provider: OwnProvider) -> String {
        format!("{}own:{{{person}}}:k:{}", self.prefix, provider.id())
    }

    fn day_key(&self, person: &str, provider: OwnProvider, day: &str) -> String {
        format!("{}own:{{{person}}}:d:{}:{day}", self.prefix, provider.id())
    }

    fn months_key(&self, person: &str) -> String {
        format!("{}own:{{{person}}}:ms", self.prefix)
    }

    fn month_key(&self, person: &str, month: &str) -> String {
        format!("{}own:{{{person}}}:m:{month}", self.prefix)
    }

    async fn read(
        &self,
        person: &str,
        provider: OwnProvider,
    ) -> Result<Option<DirEntry>, StoreError> {
        let bytes = self
            .store
            .get_bytes(&self.entry_key(person, provider))
            .await
            .map_err(|_| StoreError)?;
        match bytes {
            None => Ok(None),
            // An entry that does not parse is a store that cannot be read, never "no key".
            Some(bytes) => serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(|_| StoreError),
        }
    }

    async fn write(
        &self,
        person: &str,
        provider: OwnProvider,
        entry: &DirEntry,
    ) -> Result<(), StoreError> {
        let bytes = serde_json::to_vec(entry).map_err(|_| StoreError)?;
        let mut set = redis::cmd("SET");
        set.arg(self.entry_key(person, provider)).arg(bytes);
        self.store.command::<()>(&set).await.map_err(|_| StoreError)
    }
}

#[async_trait]
impl OwnKeyDirectory for RedisDirectory {
    async fn get(
        &self,
        person: &str,
        provider: OwnProvider,
    ) -> Result<Option<DirEntry>, StoreError> {
        self.read(person, provider).await
    }

    async fn all(&self, person: &str) -> Result<Vec<(OwnProvider, DirEntry)>, StoreError> {
        let mut out = Vec::new();
        for provider in OwnProvider::ALL {
            if let Some(entry) = self.read(person, provider).await? {
                out.push((provider, entry));
            }
        }
        Ok(out)
    }

    async fn put(
        &self,
        person: &str,
        provider: OwnProvider,
        entry: &DirEntry,
    ) -> Result<(), StoreError> {
        self.write(person, provider, entry).await
    }

    async fn set_cap(
        &self,
        person: &str,
        provider: OwnProvider,
        cap: Option<u64>,
    ) -> Result<bool, StoreError> {
        let Some(mut entry) = self.read(person, provider).await? else {
            return Ok(false);
        };
        entry.cap = cap;
        self.write(person, provider, &entry).await?;
        Ok(true)
    }

    async fn set_state(
        &self,
        person: &str,
        provider: OwnProvider,
        state: KeyState,
    ) -> Result<bool, StoreError> {
        let Some(mut entry) = self.read(person, provider).await? else {
            return Ok(false);
        };
        entry.state = state;
        self.write(person, provider, &entry).await?;
        Ok(true)
    }

    async fn touch(&self, person: &str, provider: OwnProvider, at: i64) -> Result<(), StoreError> {
        let Some(mut entry) = self.read(person, provider).await? else {
            return Ok(());
        };
        if entry.last_used_at.is_none_or(|old| at > old) {
            entry.last_used_at = Some(at);
            self.write(person, provider, &entry).await?;
        }
        Ok(())
    }

    async fn remove(
        &self,
        person: &str,
        provider: OwnProvider,
        day: &str,
    ) -> Result<(), StoreError> {
        for key in [
            self.entry_key(person, provider),
            self.day_key(person, provider, day),
        ] {
            self.store.delete(&key).await.map_err(|_| StoreError)?;
        }
        Ok(())
    }

    async fn remove_person(&self, person: &str, day: &str) -> Result<(), StoreError> {
        for provider in OwnProvider::ALL {
            self.remove(person, provider, day).await?;
        }
        let mut members = redis::cmd("SMEMBERS");
        members.arg(self.months_key(person));
        let months: Vec<String> = self.store.command(&members).await.map_err(|_| StoreError)?;
        for month in months {
            self.store
                .delete(&self.month_key(person, &month))
                .await
                .map_err(|_| StoreError)?;
        }
        self.store
            .delete(&self.months_key(person))
            .await
            .map_err(|_| StoreError)?;
        Ok(())
    }

    async fn add_tokens(
        &self,
        person: &str,
        provider: OwnProvider,
        name: &str,
        day: &str,
        month: &str,
        tokens: u64,
    ) -> Result<(), StoreError> {
        let key = self.day_key(person, provider, day);
        let mut incr = redis::cmd("INCRBY");
        incr.arg(&key).arg(tokens);
        self.store
            .command::<u64>(&incr)
            .await
            .map_err(|_| StoreError)?;
        let mut expire = redis::cmd("EXPIRE");
        expire.arg(&key).arg(2 * 86_400);
        self.store
            .command::<u64>(&expire)
            .await
            .map_err(|_| StoreError)?;
        let mut hincr = redis::cmd("HINCRBY");
        hincr
            .arg(self.month_key(person, month))
            .arg(name)
            .arg(tokens);
        self.store
            .command::<u64>(&hincr)
            .await
            .map_err(|_| StoreError)?;
        let mut sadd = redis::cmd("SADD");
        sadd.arg(self.months_key(person)).arg(month);
        self.store
            .command::<u64>(&sadd)
            .await
            .map_err(|_| StoreError)?;
        Ok(())
    }

    async fn day_tokens(
        &self,
        person: &str,
        provider: OwnProvider,
        day: &str,
    ) -> Result<u64, StoreError> {
        let mut get = redis::cmd("GET");
        get.arg(self.day_key(person, provider, day));
        let value: Option<u64> = self.store.command(&get).await.map_err(|_| StoreError)?;
        Ok(value.unwrap_or(0))
    }

    async fn served(&self, person: &str, month: &str) -> Result<BTreeMap<String, u64>, StoreError> {
        let mut all = redis::cmd("HGETALL");
        all.arg(self.month_key(person, month));
        let rows: Vec<(String, u64)> = self.store.command(&all).await.map_err(|_| StoreError)?;
        Ok(rows.into_iter().collect())
    }
}
