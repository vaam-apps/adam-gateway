//! The person's directory: for each person and provider, the vault id, the version, the models, the state, the cap and the
//! last use. It never holds a key. It also holds the day's token counter and the month's meter of what was served.
//!
//! A store that does not answer is [`StoreError`], and nothing reads that as an answer: an unreadable cap is never "no cap", and
//! an unreadable entry is never "no key".
//!
//! **Every change is atomic**, so no change is undone by another that raced it:
//!
//! * a check writes through [`OwnKeyDirectory::put_checked`], which stores only if the person's epoch and the entry's generation
//!   are what the check read. A `forget`, a `forget all` or another check that came in between changes one of them, so the check
//!   stores nothing and the caller repeats it;
//! * a cap and a state are each one atomic step on the stored entry that also moves its generation, so a check that read the
//!   entry before refuses to write over them; a use is one atomic step that moves nothing a check reads;
//! * `forget all` is one step that finds every month of the meter, and a token count is added only while the entry exists.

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
    /// A random id the directory writes when the entry is first stored, and keeps through every later check (a new version of the same
    /// key included); a forget ends it, and the next entry has a new one: a key that is forgotten and stored again at the very same
    /// version is another entry. The call path ties its corrections to it, and a late refusal to it and the version. What a check
    /// hands in here is ignored; empty on an entry that was never stored.
    #[serde(default)]
    pub eid: String,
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

/// What a check read: the person's epoch and the entry's generation. A write that carries it is stored only while both are still
/// what they were.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stamp {
    /// The person's epoch: a fresh random token that every forget writes, `""` when there is none. Compared as a string, so an
    /// epoch that expired or was evicted can never be taken for the one a check read.
    epoch: String,
    generation: u64,
}

/// What [`OwnKeyDirectory::reserve_day`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reserve {
    /// The tokens are on the counter. The string is the id of that counter: a random id written when the counter is created, kept by a
    /// forget of one provider and deleted with the counter by forget-all. A call's correction names it, so a call that began on a
    /// counter that has been erased since never changes the counter that came after it.
    Booked(String),
    /// The counter is at or over the cap: nothing was booked.
    CapReached,
    /// The person holds no key for the provider (a forget came first): nothing was booked.
    NoKey,
    /// The person holds another entry than the one the call began with (a check or a forget and a new check came in between):
    /// nothing was booked.
    Replaced,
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
    /// The entry, with the stamp a later [`put_checked`](Self::put_checked) needs.
    async fn get_stamped(
        &self,
        person: &str,
        provider: OwnProvider,
    ) -> Result<(Option<DirEntry>, Stamp), StoreError>;
    /// Every provider the person holds, in the order of [`OwnProvider::ALL`].
    async fn all(&self, person: &str) -> Result<Vec<(OwnProvider, DirEntry)>, StoreError>;
    /// Store a checked entry (`state` ready) only if nothing changed since `stamp`; the stored last use is kept. `false` when
    /// something did: nothing was written.
    async fn put_checked(
        &self,
        person: &str,
        provider: OwnProvider,
        stamp: &Stamp,
        entry: &DirEntry,
    ) -> Result<bool, StoreError>;
    /// Set the cap. `false` when the person holds no key for the provider.
    async fn set_cap(
        &self,
        person: &str,
        provider: OwnProvider,
        cap: Option<u64>,
    ) -> Result<bool, StoreError>;
    /// Set the state of the key at vault `version`. `false`, and nothing changed, when the person holds no key for the provider or
    /// the entry is at another version: a late refusal of an old key never touches a newer one.
    async fn set_state(
        &self,
        person: &str,
        provider: OwnProvider,
        version: u64,
        state: KeyState,
    ) -> Result<bool, StoreError>;
    /// Record a use at `at` (unix seconds); never moves it back.
    async fn touch(&self, person: &str, provider: OwnProvider, at: i64) -> Result<(), StoreError>;
    /// Drop the entry, the cap and the counters of one provider.
    async fn remove(&self, person: &str, provider: OwnProvider) -> Result<(), StoreError>;
    /// Drop everything of a person: every entry, cap and counter, and the monthly meters.
    async fn remove_person(&self, person: &str) -> Result<(), StoreError>;
    /// Add the tokens a call used to the day's counter and to the month's meter of the model `name`, while the entry exists.
    async fn add_tokens(
        &self,
        person: &str,
        provider: OwnProvider,
        name: &str,
        day: &str,
        month: &str,
        tokens: u64,
    ) -> Result<(), StoreError>;
    /// Book `tokens` on the day's counter of one key, in one step with the cap the entry holds at that moment: when the counter is
    /// already at or over it nothing is booked. Only while the person holds this very entry (`eid`).
    async fn reserve_day(
        &self,
        person: &str,
        provider: OwnProvider,
        day: &str,
        tokens: u64,
        eid: &str,
    ) -> Result<Reserve, StoreError>;
    /// Move the day's counter by `delta` (negative to give back), never below 0, while the counter exists. A forget of one provider keeps
    /// the counter, so a call that ends after it still corrects its booking; only forget-all deletes it, and then nothing brings it back.
    async fn adjust_day(
        &self,
        person: &str,
        provider: OwnProvider,
        day: &str,
        delta: i64,
        cid: &str,
    ) -> Result<(), StoreError>;
    /// Add tokens the provider counted to the month's meter of the model `name`, while the provider's counter exists (a forget of the
    /// provider keeps it, forget-all deletes it). The day's counter is not touched.
    async fn add_served(
        &self,
        person: &str,
        provider: OwnProvider,
        name: &str,
        month: &str,
        tokens: u64,
        cid: &str,
    ) -> Result<(), StoreError>;
    /// Set the state of this very entry (`eid`) at this vault `version`. `false`, and nothing changed, when the person holds another
    /// entry, none, or the same entry at another version (a check replaced the key since).
    async fn set_state_of(
        &self,
        person: &str,
        provider: OwnProvider,
        eid: &str,
        version: u64,
        state: KeyState,
    ) -> Result<bool, StoreError>;
    /// The tokens counted on one key on `day` (`YYYYMMDD`).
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
    reads: std::sync::atomic::AtomicU64,
    remove_delay_ms: std::sync::atomic::AtomicU64,
}

#[derive(Default)]
struct MemoryInner {
    /// The id of each provider's counters, made with them.
    cids: BTreeMap<(String, OwnProvider), String>,
    epochs: BTreeMap<String, String>,
    entries: BTreeMap<(String, OwnProvider), (DirEntry, u64)>,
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

    /// Make a forget take this long before it acts, as a slow store does (a test uses it to put a read in the middle).
    pub fn set_remove_delay(&self, delay: std::time::Duration) {
        self.remove_delay_ms.store(
            u64::try_from(delay.as_millis()).unwrap_or(u64::MAX),
            std::sync::atomic::Ordering::SeqCst,
        );
    }

    async fn remove_delayed(&self) {
        let ms = self
            .remove_delay_ms
            .load(std::sync::atomic::Ordering::SeqCst);
        if ms > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
        }
    }

    /// How many entries a `get` or an `all` was asked for (a test reads it).
    #[must_use]
    pub fn reads(&self) -> u64 {
        self.reads.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn check(&self) -> Result<(), StoreError> {
        if self.down.load(std::sync::atomic::Ordering::SeqCst) {
            Err(StoreError)
        } else {
            Ok(())
        }
    }

    /// Write an entry whatever the stamp says: for a test's set-up only. The gateway's own code never calls it.
    pub async fn put(
        &self,
        person: &str,
        provider: OwnProvider,
        entry: &DirEntry,
    ) -> Result<(), StoreError> {
        self.check()?;
        let mut inner = self.inner.lock().await;
        let generation = inner
            .entries
            .get(&(person.to_owned(), provider))
            .map_or(0, |(_, g)| *g);
        let mut stored = entry.clone();
        // An entry has an id, as one that a check stored: the one it had, else a new one.
        if stored.eid.is_empty() {
            stored.eid = inner
                .entries
                .get(&(person.to_owned(), provider))
                .map(|(e, _)| e.eid.clone())
                .filter(|eid| !eid.is_empty())
                .unwrap_or_else(fresh_epoch);
        }
        inner
            .entries
            .insert((person.to_owned(), provider), (stored, generation + 1));
        Ok(())
    }

    /// Everything held for a person, as text: a test searches it for what must not be there.
    pub async fn dump(&self, person: &str) -> String {
        let inner = self.inner.lock().await;
        let entries: Vec<_> = inner
            .entries
            .iter()
            .filter(|((p, _), _)| p == person)
            .map(|(_, (e, _))| format!("{e:?}"))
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
        self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(self
            .inner
            .lock()
            .await
            .entries
            .get(&(person.to_owned(), provider))
            .map(|(e, _)| e.clone()))
    }

    async fn get_stamped(
        &self,
        person: &str,
        provider: OwnProvider,
    ) -> Result<(Option<DirEntry>, Stamp), StoreError> {
        self.check()?;
        let inner = self.inner.lock().await;
        let epoch = inner.epochs.get(person).cloned().unwrap_or_default();
        let held = inner.entries.get(&(person.to_owned(), provider));
        Ok((
            held.map(|(e, _)| e.clone()),
            Stamp {
                epoch,
                generation: held.map_or(0, |(_, g)| *g),
            },
        ))
    }

    async fn all(&self, person: &str) -> Result<Vec<(OwnProvider, DirEntry)>, StoreError> {
        self.check()?;
        self.reads.fetch_add(7, std::sync::atomic::Ordering::SeqCst);
        let inner = self.inner.lock().await;
        Ok(OwnProvider::ALL
            .into_iter()
            .filter_map(|p| {
                inner
                    .entries
                    .get(&(person.to_owned(), p))
                    .map(|(e, _)| (p, e.clone()))
            })
            .collect())
    }

    async fn put_checked(
        &self,
        person: &str,
        provider: OwnProvider,
        stamp: &Stamp,
        entry: &DirEntry,
    ) -> Result<bool, StoreError> {
        self.check()?;
        let mut inner = self.inner.lock().await;
        let epoch = inner.epochs.get(person).cloned().unwrap_or_default();
        let slot = (person.to_owned(), provider);
        let held = inner.entries.get(&slot);
        if epoch != stamp.epoch || held.map_or(0, |(_, g)| *g) != stamp.generation {
            return Ok(false);
        }
        let mut next = entry.clone();
        next.last_used_at = held.and_then(|(e, _)| e.last_used_at);
        // A check keeps the entry's id; only an entry that is stored after a forget gets a new one.
        next.eid = held
            .map(|(e, _)| e.eid.clone())
            .filter(|eid| !eid.is_empty())
            .unwrap_or_else(fresh_epoch);
        inner.entries.insert(slot, (next, stamp.generation + 1));
        Ok(true)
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
            .map(|(e, g)| {
                e.cap = cap;
                *g += 1;
            })
            .is_some())
    }

    async fn set_state(
        &self,
        person: &str,
        provider: OwnProvider,
        version: u64,
        state: KeyState,
    ) -> Result<bool, StoreError> {
        self.check()?;
        let mut inner = self.inner.lock().await;
        Ok(inner
            .entries
            .get_mut(&(person.to_owned(), provider))
            .filter(|(e, _)| e.version == version)
            .map(|(e, g)| {
                e.state = state;
                *g += 1;
            })
            .is_some())
    }

    async fn touch(&self, person: &str, provider: OwnProvider, at: i64) -> Result<(), StoreError> {
        self.check()?;
        if let Some((e, _)) = self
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

    async fn remove(&self, person: &str, provider: OwnProvider) -> Result<(), StoreError> {
        self.check()?;
        self.remove_delayed().await;
        let mut inner = self.inner.lock().await;
        inner.epochs.insert(person.to_owned(), fresh_epoch());
        inner.entries.remove(&(person.to_owned(), provider));
        // The day's counter stays: forgetting a key and checking it again does not restart the cap. Forget-all deletes it.
        Ok(())
    }

    async fn remove_person(&self, person: &str) -> Result<(), StoreError> {
        self.check()?;
        self.remove_delayed().await;
        let mut inner = self.inner.lock().await;
        inner.epochs.insert(person.to_owned(), fresh_epoch());
        inner.entries.retain(|(p, _), _| p != person);
        inner.day.retain(|(p, _, _), _| p != person);
        inner.cids.retain(|(p, _), _| p != person);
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
        if !inner.entries.contains_key(&(person.to_owned(), provider)) {
            return Ok(());
        }
        inner
            .cids
            .entry((person.to_owned(), provider))
            .or_insert_with(fresh_epoch);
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

    async fn reserve_day(
        &self,
        person: &str,
        provider: OwnProvider,
        day: &str,
        tokens: u64,
        eid: &str,
    ) -> Result<Reserve, StoreError> {
        self.check()?;
        let mut inner = self.inner.lock().await;
        let Some((held, _)) = inner.entries.get(&(person.to_owned(), provider)) else {
            return Ok(Reserve::NoKey);
        };
        if held.eid != eid {
            return Ok(Reserve::Replaced);
        }
        let cap = held.cap;
        let cid = inner
            .cids
            .entry((person.to_owned(), provider))
            .or_insert_with(fresh_epoch)
            .clone();
        let counter = inner
            .day
            .entry((person.to_owned(), provider, day.to_owned()))
            .or_default();
        if cap.is_some_and(|cap| *counter >= cap) {
            return Ok(Reserve::CapReached);
        }
        *counter = counter.saturating_add(tokens);
        Ok(Reserve::Booked(cid))
    }

    async fn adjust_day(
        &self,
        person: &str,
        provider: OwnProvider,
        day: &str,
        delta: i64,
        cid: &str,
    ) -> Result<(), StoreError> {
        self.check()?;
        let mut inner = self.inner.lock().await;
        if inner
            .cids
            .get(&(person.to_owned(), provider))
            .map(String::as_str)
            != Some(cid)
        {
            return Ok(());
        }
        let counter = inner
            .day
            .entry((person.to_owned(), provider, day.to_owned()))
            .or_default();
        *counter = if delta < 0 {
            counter.saturating_sub(delta.unsigned_abs())
        } else {
            counter.saturating_add(delta.unsigned_abs())
        };
        Ok(())
    }

    async fn add_served(
        &self,
        person: &str,
        provider: OwnProvider,
        name: &str,
        month: &str,
        tokens: u64,
        cid: &str,
    ) -> Result<(), StoreError> {
        self.check()?;
        let mut inner = self.inner.lock().await;
        if inner
            .cids
            .get(&(person.to_owned(), provider))
            .map(String::as_str)
            != Some(cid)
        {
            return Ok(());
        }
        *inner
            .month
            .entry((person.to_owned(), month.to_owned()))
            .or_default()
            .entry(name.to_owned())
            .or_default() += tokens;
        Ok(())
    }

    async fn set_state_of(
        &self,
        person: &str,
        provider: OwnProvider,
        eid: &str,
        version: u64,
        state: KeyState,
    ) -> Result<bool, StoreError> {
        self.check()?;
        let mut inner = self.inner.lock().await;
        Ok(inner
            .entries
            .get_mut(&(person.to_owned(), provider))
            .filter(|(e, _)| e.eid == eid && e.version == version)
            .map(|(e, g)| {
                e.state = state;
                *g += 1;
            })
            .is_some())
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

/// A fresh random epoch: 128 bits that no earlier epoch had, so one that expired can never be mistaken for another.
fn fresh_epoch() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// How long the epoch of a person is kept after a forget: far longer than a check may last, so a check that read the epoch before
/// the forget always meets a changed one.
const EPOCH_TTL_SECS: u64 = 86_400;

/// Store a checked entry if the person's epoch and the entry's generation are what the check read, keeping the stored last use.
/// Keys: the epoch, the entry. Arguments: epoch, generation, vault id, version, models, state, cap (empty: none).
const PUT_CHECKED: &str = r"
local epoch = redis.call('GET', KEYS[1]) or ''
if epoch ~= ARGV[1] then return 0 end
local gen = tonumber(redis.call('HGET', KEYS[2], 'gen') or '0')
if gen ~= tonumber(ARGV[2]) then return 0 end
local eid = redis.call('HGET', KEYS[2], 'eid')
if not eid or eid == '' then eid = ARGV[8] end
redis.call('HSET', KEYS[2], 'vault_id', ARGV[3], 'version', ARGV[4], 'models', ARGV[5], 'state', ARGV[6], 'cap', ARGV[7], 'eid', eid, 'gen', gen + 1)
return 1
";

/// Set one field of an entry that exists, and move its generation, so a check that read the entry before refuses to write over the
/// change. Keys: the entry. Arguments: the field, the value.
const SET_FIELD: &str = r"
if redis.call('EXISTS', KEYS[1]) == 0 then return 0 end
redis.call('HSET', KEYS[1], ARGV[1], ARGV[2])
redis.call('HINCRBY', KEYS[1], 'gen', 1)
return 1
";

/// Set the state of an entry that exists and is at the vault version the change is about; anything else changes nothing. Keys: the
/// entry. Arguments: the version, the state.
const SET_STATE: &str = r"
if redis.call('EXISTS', KEYS[1]) == 0 then return 0 end
if redis.call('HGET', KEYS[1], 'version') ~= ARGV[1] then return 0 end
redis.call('HSET', KEYS[1], 'state', ARGV[2])
redis.call('HINCRBY', KEYS[1], 'gen', 1)
return 1
";

/// Move the last use forward on an entry that exists. Keys: the entry. Arguments: the time.
const TOUCH: &str = r"
if redis.call('EXISTS', KEYS[1]) == 0 then return 0 end
local last = tonumber(redis.call('HGET', KEYS[1], 'last') or '')
if last == nil or last < tonumber(ARGV[1]) then redis.call('HSET', KEYS[1], 'last', ARGV[1]) end
return 1
";

/// Forget one provider. The entry and the counters go **first**, then a fresh epoch is written, so a store that refuses the write
/// (a Redis at its memory limit) has still deleted what was to be forgotten, and the caller repeats the forget. A check in flight
/// then stores nothing: the epoch it read is not the one that stands. Keys: the epoch, the entry, the counters. Arguments: the
/// epoch's time to live, the fresh epoch.
const REMOVE: &str = r"
redis.call('DEL', KEYS[2])
redis.call('SET', KEYS[1], ARGV[2], 'EX', ARGV[1])
return 1
";

/// Forget a person: every entry, counter and monthly meter goes first, then a fresh epoch is written, in one step. Keys: the epoch,
/// the set of months, then the seven entries and the seven counters. Arguments: the epoch's time to live, the fresh epoch, the base
/// of the person's keys (for the months, which are only known from the set).
const REMOVE_PERSON: &str = r"
local months = redis.call('SMEMBERS', KEYS[2])
for i = 3, #KEYS do
  redis.call('DEL', KEYS[i])
end
for _, month in ipairs(months) do
  redis.call('DEL', ARGV[3] .. ':m:' .. month)
end
redis.call('DEL', KEYS[2])
redis.call('SET', KEYS[1], ARGV[2], 'EX', ARGV[1])
return 1
";

/// Add tokens while the entry exists. The month is recorded with its meter in the same step, so `forget all` finds both. Keys:
/// the entry, the day's counters, the set of months, the month's meter. Arguments: the day, the tokens, the month, the name, the
/// counters' time to live.
const ADD_TOKENS: &str = r"
if redis.call('EXISTS', KEYS[1]) == 0 then return 0 end
redis.call('SADD', KEYS[3], ARGV[3])
redis.call('HINCRBY', KEYS[4], ARGV[4], ARGV[2])
redis.call('HINCRBY', KEYS[2], ARGV[1], ARGV[2])
if not redis.call('HGET', KEYS[2], 'cid') then redis.call('HSET', KEYS[2], 'cid', ARGV[6]) end
redis.call('EXPIRE', KEYS[2], ARGV[5])
return 1
";

/// Book tokens on the day's counter in one step with the cap the entry holds now. Keys: the entry, the day's counters. Arguments: the day,
/// the tokens, the counters' time to live, the entry's id. Answers 0 for a person with no key, 1 booked, 2 at or over the cap, 3 for another
/// entry than the call began with.
const RESERVE_DAY: &str = r"
if redis.call('EXISTS', KEYS[1]) == 0 then return '0' end
if (redis.call('HGET', KEYS[1], 'eid') or '') ~= ARGV[4] then return '3' end
local cap = redis.call('HGET', KEYS[1], 'cap')
local used = tonumber(redis.call('HGET', KEYS[2], ARGV[1]) or '0')
if cap and cap ~= '' and used >= tonumber(cap) then return '2' end
local cid = redis.call('HGET', KEYS[2], 'cid')
redis.call('HINCRBY', KEYS[2], ARGV[1], ARGV[2])
if not cid then
  cid = ARGV[5]
  redis.call('HSET', KEYS[2], 'cid', cid)
end
redis.call('EXPIRE', KEYS[2], ARGV[3])
return '1:' .. cid
";

/// Move the day's counter by a signed amount, never below 0, while these very counters exist (a forget of one provider keeps them;
/// forget-all deletes them, and counters made after it have another id). Keys: the entry (declared, not read), the day's counters.
/// Arguments: the day, the delta, the counters' time to live, the counters' id.
const ADJUST_DAY: &str = r"
if redis.call('HGET', KEYS[2], 'cid') ~= ARGV[4] then return 0 end
local used = tonumber(redis.call('HGET', KEYS[2], ARGV[1]) or '0')
local now = used + tonumber(ARGV[2])
if now < 0 then now = 0 end
redis.call('HSET', KEYS[2], ARGV[1], now)
redis.call('EXPIRE', KEYS[2], ARGV[3])
return 1
";

/// Add to the month's meter, with the month in the set `forget all` reads, while these very counters exist. Keys: the day's counters,
/// the set of months, the month's meter. Arguments: the month, the name, the tokens, the counters' id.
const ADD_SERVED: &str = r"
if redis.call('HGET', KEYS[1], 'cid') ~= ARGV[4] then return 0 end
redis.call('SADD', KEYS[2], ARGV[1])
redis.call('HINCRBY', KEYS[3], ARGV[2], ARGV[3])
return 1
";

/// Set the state of this very entry at this version. Keys: the entry. Arguments: the entry's id, the version, the state.
const SET_STATE_OF: &str = r"
if redis.call('EXISTS', KEYS[1]) == 0 then return 0 end
if (redis.call('HGET', KEYS[1], 'eid') or '') ~= ARGV[1] then return 0 end
if redis.call('HGET', KEYS[1], 'version') ~= ARGV[2] then return 0 end
redis.call('HSET', KEYS[1], 'state', ARGV[3])
redis.call('HINCRBY', KEYS[1], 'gen', 1)
return 1
";

/// The directory in the gateway's Redis. No key is ever written: only the entry, the counters and the meter.
///
/// | Key | Value |
/// |---|---|
/// | `<p>own:{<person>}:e` | the person's epoch, moved by every forget, kept a day after it |
/// | `<p>own:{<person>}:k:<provider>` | a hash: `vault_id`, `version`, `models` (JSON), `state`, `cap` (empty: none), `last` (empty: never), `gen` |
/// | `<p>own:{<person>}:c:<provider>` | a hash, day (`YYYYMMDD`) to tokens, expires after two days |
/// | `<p>own:{<person>}:m:<YYYY-MM>` | a hash, chat name to tokens, no expiry |
/// | `<p>own:{<person>}:ms` | a set of the months that have a meter, so `forget all` finds them |
///
/// The braces are hash tags: everything of a person is in one slot on a cluster. Every change is one script, so it is atomic.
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

    fn base(&self, person: &str) -> String {
        format!("{}own:{{{person}}}", self.prefix)
    }

    fn epoch_key(&self, person: &str) -> String {
        format!("{}:e", self.base(person))
    }

    fn entry_key(&self, person: &str, provider: OwnProvider) -> String {
        format!("{}:k:{}", self.base(person), provider.id())
    }

    fn day_key(&self, person: &str, provider: OwnProvider) -> String {
        format!("{}:c:{}", self.base(person), provider.id())
    }

    fn months_key(&self, person: &str) -> String {
        format!("{}:ms", self.base(person))
    }

    fn month_key(&self, person: &str, month: &str) -> String {
        format!("{}:m:{month}", self.base(person))
    }

    async fn run<T: redis::FromRedisValue>(
        &self,
        script: &str,
        keys: &[String],
        args: &[String],
    ) -> Result<T, StoreError> {
        let mut eval = redis::cmd("EVAL");
        eval.arg(script).arg(keys.len());
        for key in keys {
            eval.arg(key);
        }
        for arg in args {
            eval.arg(arg);
        }
        self.store.command(&eval).await.map_err(|_| StoreError)
    }

    async fn epoch(&self, person: &str) -> Result<String, StoreError> {
        let mut get = redis::cmd("GET");
        get.arg(self.epoch_key(person));
        let value: Option<String> = self.store.command(&get).await.map_err(|_| StoreError)?;
        Ok(value.unwrap_or_default())
    }

    /// The hash of an entry, read whole; an entry that does not parse is a store that cannot be read, never "no key".
    async fn read(
        &self,
        person: &str,
        provider: OwnProvider,
    ) -> Result<Option<(DirEntry, u64)>, StoreError> {
        let mut all = redis::cmd("HGETALL");
        all.arg(self.entry_key(person, provider));
        let rows: Vec<(String, String)> = self.store.command(&all).await.map_err(|_| StoreError)?;
        if rows.is_empty() {
            return Ok(None);
        }
        let field = |name: &str| {
            rows.iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.as_str())
        };
        let parse = || -> Option<(DirEntry, u64)> {
            let models: Vec<ModelRow> = serde_json::from_str(field("models")?).ok()?;
            let cap = match field("cap")? {
                "" => None,
                n => Some(n.parse().ok()?),
            };
            let last_used_at = match field("last").unwrap_or("") {
                "" => None,
                n => Some(n.parse().ok()?),
            };
            let state = match field("state")? {
                "ready" => KeyState::Ready,
                "refused" => KeyState::Refused,
                _ => return None,
            };
            Some((
                DirEntry {
                    vault_id: field("vault_id")?.to_owned(),
                    version: field("version")?.parse().ok()?,
                    models: models.into_iter().map(Into::into).collect(),
                    state,
                    cap,
                    last_used_at,
                    eid: field("eid").unwrap_or("").to_owned(),
                },
                field("gen")?.parse().ok()?,
            ))
        };
        parse().map(Some).ok_or(StoreError)
    }
}

#[derive(Serialize, Deserialize)]
struct ModelRow {
    name: String,
    id: String,
    label: String,
}

impl From<ModelRow> for OwnModel {
    fn from(row: ModelRow) -> Self {
        Self {
            name: row.name,
            id: row.id,
            label: row.label,
        }
    }
}

#[async_trait]
impl OwnKeyDirectory for RedisDirectory {
    async fn get(
        &self,
        person: &str,
        provider: OwnProvider,
    ) -> Result<Option<DirEntry>, StoreError> {
        Ok(self.read(person, provider).await?.map(|(e, _)| e))
    }

    async fn get_stamped(
        &self,
        person: &str,
        provider: OwnProvider,
    ) -> Result<(Option<DirEntry>, Stamp), StoreError> {
        // The epoch first: a forget after it changes the epoch, a change after the entry changes the generation, and either one
        // makes the write refuse.
        let epoch = self.epoch(person).await?;
        let held = self.read(person, provider).await?;
        Ok((
            held.as_ref().map(|(e, _)| e.clone()),
            Stamp {
                epoch,
                generation: held.map_or(0, |(_, g)| g),
            },
        ))
    }

    async fn all(&self, person: &str) -> Result<Vec<(OwnProvider, DirEntry)>, StoreError> {
        let mut out = Vec::new();
        for provider in OwnProvider::ALL {
            if let Some((entry, _)) = self.read(person, provider).await? {
                out.push((provider, entry));
            }
        }
        Ok(out)
    }

    async fn put_checked(
        &self,
        person: &str,
        provider: OwnProvider,
        stamp: &Stamp,
        entry: &DirEntry,
    ) -> Result<bool, StoreError> {
        let models: Vec<ModelRow> = entry
            .models
            .iter()
            .map(|m| ModelRow {
                name: m.name.clone(),
                id: m.id.clone(),
                label: m.label.clone(),
            })
            .collect();
        let models = serde_json::to_string(&models).map_err(|_| StoreError)?;
        let state = match entry.state {
            KeyState::Ready => "ready",
            KeyState::Refused => "refused",
        };
        let written: u64 = self
            .run(
                PUT_CHECKED,
                &[self.epoch_key(person), self.entry_key(person, provider)],
                &[
                    stamp.epoch.clone(),
                    stamp.generation.to_string(),
                    entry.vault_id.clone(),
                    entry.version.to_string(),
                    models,
                    state.to_owned(),
                    entry.cap.map_or_else(String::new, |c| c.to_string()),
                    fresh_epoch(),
                ],
            )
            .await?;
        Ok(written == 1)
    }

    async fn set_cap(
        &self,
        person: &str,
        provider: OwnProvider,
        cap: Option<u64>,
    ) -> Result<bool, StoreError> {
        let set: u64 = self
            .run(
                SET_FIELD,
                &[self.entry_key(person, provider)],
                &[
                    "cap".to_owned(),
                    cap.map_or_else(String::new, |c| c.to_string()),
                ],
            )
            .await?;
        Ok(set == 1)
    }

    async fn set_state(
        &self,
        person: &str,
        provider: OwnProvider,
        version: u64,
        state: KeyState,
    ) -> Result<bool, StoreError> {
        let word = match state {
            KeyState::Ready => "ready",
            KeyState::Refused => "refused",
        };
        let set: u64 = self
            .run(
                SET_STATE,
                &[self.entry_key(person, provider)],
                &[version.to_string(), word.to_owned()],
            )
            .await?;
        Ok(set == 1)
    }

    async fn touch(&self, person: &str, provider: OwnProvider, at: i64) -> Result<(), StoreError> {
        let _: u64 = self
            .run(
                TOUCH,
                &[self.entry_key(person, provider)],
                &[at.to_string()],
            )
            .await?;
        Ok(())
    }

    async fn remove(&self, person: &str, provider: OwnProvider) -> Result<(), StoreError> {
        let _: u64 = self
            .run(
                REMOVE,
                &[
                    self.epoch_key(person),
                    self.entry_key(person, provider),
                    self.day_key(person, provider),
                ],
                &[EPOCH_TTL_SECS.to_string(), fresh_epoch()],
            )
            .await?;
        Ok(())
    }

    async fn remove_person(&self, person: &str) -> Result<(), StoreError> {
        // Every key the script touches that is known beforehand is declared; only the months come from the set.
        let mut keys = vec![self.epoch_key(person), self.months_key(person)];
        keys.extend(OwnProvider::ALL.iter().map(|p| self.entry_key(person, *p)));
        keys.extend(OwnProvider::ALL.iter().map(|p| self.day_key(person, *p)));
        let _: u64 = self
            .run(
                REMOVE_PERSON,
                &keys,
                &[EPOCH_TTL_SECS.to_string(), fresh_epoch(), self.base(person)],
            )
            .await?;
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
        let _: u64 = self
            .run(
                ADD_TOKENS,
                &[
                    self.entry_key(person, provider),
                    self.day_key(person, provider),
                    self.months_key(person),
                    self.month_key(person, month),
                ],
                &[
                    day.to_owned(),
                    tokens.to_string(),
                    month.to_owned(),
                    name.to_owned(),
                    (2 * 86_400).to_string(),
                    fresh_epoch(),
                ],
            )
            .await?;
        Ok(())
    }

    async fn reserve_day(
        &self,
        person: &str,
        provider: OwnProvider,
        day: &str,
        tokens: u64,
        eid: &str,
    ) -> Result<Reserve, StoreError> {
        let done: String = self
            .run(
                RESERVE_DAY,
                &[
                    self.entry_key(person, provider),
                    self.day_key(person, provider),
                ],
                &[
                    day.to_owned(),
                    tokens.to_string(),
                    (2 * 86_400).to_string(),
                    eid.to_owned(),
                    fresh_epoch(),
                ],
            )
            .await?;
        Ok(match done.split_once(':') {
            Some(("1", cid)) => Reserve::Booked(cid.to_owned()),
            _ => match done.as_str() {
                "2" => Reserve::CapReached,
                "3" => Reserve::Replaced,
                _ => Reserve::NoKey,
            },
        })
    }

    async fn adjust_day(
        &self,
        person: &str,
        provider: OwnProvider,
        day: &str,
        delta: i64,
        cid: &str,
    ) -> Result<(), StoreError> {
        let _: u64 = self
            .run(
                ADJUST_DAY,
                &[
                    self.entry_key(person, provider),
                    self.day_key(person, provider),
                ],
                &[
                    day.to_owned(),
                    delta.to_string(),
                    (2 * 86_400).to_string(),
                    cid.to_owned(),
                ],
            )
            .await?;
        Ok(())
    }

    async fn add_served(
        &self,
        person: &str,
        provider: OwnProvider,
        name: &str,
        month: &str,
        tokens: u64,
        cid: &str,
    ) -> Result<(), StoreError> {
        let _: u64 = self
            .run(
                ADD_SERVED,
                &[
                    self.day_key(person, provider),
                    self.months_key(person),
                    self.month_key(person, month),
                ],
                &[
                    month.to_owned(),
                    name.to_owned(),
                    tokens.to_string(),
                    cid.to_owned(),
                ],
            )
            .await?;
        Ok(())
    }

    async fn set_state_of(
        &self,
        person: &str,
        provider: OwnProvider,
        eid: &str,
        version: u64,
        state: KeyState,
    ) -> Result<bool, StoreError> {
        let word = match state {
            KeyState::Ready => "ready",
            KeyState::Refused => "refused",
        };
        let set: u64 = self
            .run(
                SET_STATE_OF,
                &[self.entry_key(person, provider)],
                &[eid.to_owned(), version.to_string(), word.to_owned()],
            )
            .await?;
        Ok(set == 1)
    }

    async fn day_tokens(
        &self,
        person: &str,
        provider: OwnProvider,
        day: &str,
    ) -> Result<u64, StoreError> {
        let mut get = redis::cmd("HGET");
        get.arg(self.day_key(person, provider)).arg(day);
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
