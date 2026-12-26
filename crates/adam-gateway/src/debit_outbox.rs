//! The debit outbox (ADR-AG-0003): a debit that leaves the in-memory queue without `recorded` or `replayed` is written to
//! the gateway's own Redis (the response store's, ADR-AG-0001) and sent again from there, instead of being forgotten.
//!
//! * **What goes in.** A debit dropped because the queue is full (due at once), one still queued when the gateway stops
//!   (due at once), and one adam-treasury refused with an answer that retrying does not change (due an hour later, then
//!   every six hours). An entry is the [`Batch`] as it would be sent (account, member, model, token counts, event ids)
//!   with why it waits and the refusal's rule. Never a prompt, an answer or a price.
//! * **Keys.** Under a prefix of their own (default [`DEFAULT_PREFIX`], beside the store's `gw:responses:`):
//!   `{prefix}{event_id}` holds the entry, and the sorted set `{prefix}due` holds one member `{reason}:{event_id}` per
//!   entry, scored by the next attempt's time (Unix milliseconds). `{prefix}{event_id}#claim` is a replica's claim. Every
//!   command names one key, so the outbox works the same on one node and on a cluster (a prefix holds no hash tag).
//! * **The resender** runs on every replica. It takes the due members, claims each with `SET NX PX` (a claim that
//!   expires, so a replica that dies mid-send frees it), sends the batch once and deletes the entry on `recorded` or
//!   `replayed`. adam-treasury takes each event once by its id, so a resend is always safe.
//! * **Expiry.** An entry older than `parkDays` is deleted, counted as `llm_debit_total{outcome="expired"}` and logged with
//!   its event id: the only way a debit is now given up. Each entry also carries a Redis TTL a day past that, so nothing
//!   outlives it if no replica runs.
//! * **Redis down.** A write that fails is a debit dropped as before: counted, logged, still in the usage log. The outbox
//!   is never on the answer's path.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::redis_store::RedisStore;
use adam_billing::{Billing, ErrorClass};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

use crate::debit::{Batch, DebitSettings, with_jitter};
use crate::telemetry::Telemetry;

/// The default `budget.treasury.debit.outbox.keyPrefix`: beside the response store's `gw:responses:`.
pub const DEFAULT_PREFIX: &str = "gw:debits:";
/// The default `budget.treasury.debit.outbox.parkDays`.
pub const DEFAULT_PARK_DAYS: u64 = 7;
/// A refused debit's first wait: time for an operator to add the price or open the account.
pub const FIRST_REFUSAL_WAIT: Duration = Duration::from_secs(60 * 60);
/// The wait after each later refusal.
pub const REFUSAL_WAIT: Duration = Duration::from_secs(6 * 60 * 60);
/// How long a replica's claim on an entry lasts: longer than one send (adam-treasury's timeout is at most 10 s).
pub const CLAIM: Duration = Duration::from_secs(60);
/// How often the resender looks for due entries.
pub const POLL: Duration = Duration::from_secs(1);
/// How often the resender counts the entries for `llm_debit_outbox`.
pub const COUNT_EVERY: Duration = Duration::from_secs(15);
/// The most due entries one look takes.
const BATCH: usize = 100;
/// How much longer than `parkDays` an entry's key lives in Redis.
const TTL_MARGIN: Duration = Duration::from_secs(24 * 60 * 60);
/// The name of the sorted set, after the prefix.
const DUE: &str = "due";
/// The suffix of a claim's key. `#` is never in an event id ([`valid_event_id`]).
const CLAIM_SUFFIX: &str = "#claim";

/// Why an entry waits. It is also the `reason` of `llm_debit_outbox`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Reason {
    /// The queue was full.
    Dropped,
    /// adam-treasury refused it with an answer that retrying does not change.
    Refused,
    /// It was still queued when the gateway stopped.
    Stopped,
}

impl Reason {
    /// Every reason, in the gauge's order.
    pub const ALL: [Self; 3] = [Self::Dropped, Self::Refused, Self::Stopped];

    /// The word of the reason, as the gauge and the due set name it.
    #[must_use]
    pub fn word(self) -> &'static str {
        match self {
            Self::Dropped => "dropped",
            Self::Refused => "refused",
            Self::Stopped => "stopped",
        }
    }

    fn parse(word: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|reason| reason.word() == word)
    }
}

/// One debit waiting in the outbox.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Entry {
    /// What is sent.
    pub batch: Batch,
    /// Why it waits.
    pub reason: Reason,
    /// The rule of adam-treasury's last refusal (`unpriced_model`), when it named one. A fixed word, safe to log.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule: Option<String>,
    /// When it went into the outbox. `parkDays` counts from here.
    pub spilled_at: DateTime<Utc>,
    /// Sends from the outbox that adam-treasury did not answer.
    #[serde(default)]
    pub attempts: u32,
    /// Refusals so far, the queue's included.
    #[serde(default)]
    pub refusals: u32,
}

impl Entry {
    /// A new entry for `batch`, written at `now`.
    #[must_use]
    pub fn new(batch: Batch, reason: Reason, rule: Option<String>, now: DateTime<Utc>) -> Self {
        let refusals = u32::from(reason == Reason::Refused);
        Self {
            batch,
            reason,
            rule,
            spilled_at: now,
            attempts: 0,
            refusals,
        }
    }

    /// The first attempt's time: an hour after a refusal, at once otherwise.
    #[must_use]
    pub fn first_due(&self, now: DateTime<Utc>) -> DateTime<Utc> {
        if self.reason == Reason::Refused {
            now + FIRST_REFUSAL_WAIT
        } else {
            now
        }
    }
}

/// The outbox could not answer. Names no key and no value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("the debit outbox did not answer")]
pub struct OutboxError;

/// Whether `id` can be a key's last part: 1 to 128 of `A-Z a-z 0-9 _ -` (the gateway's event ids are 26-character ULID texts, and those of earlier versions 36-character UUIDs: both pass), and not the
/// due set's name.
#[must_use]
pub fn valid_event_id(id: &str) -> bool {
    id != DUE && crate::store::valid_response_id(id)
}

/// The member of the due set for one entry.
fn member(reason: Reason, event_id: &str) -> String {
    format!("{}:{event_id}", reason.word())
}

/// A member of the due set read back, or `None` for one the gateway did not write.
fn parse_member(text: &str) -> Option<(Reason, String)> {
    let (word, id) = text.split_once(':')?;
    let reason = Reason::parse(word)?;
    valid_event_id(id).then(|| (reason, id.to_owned()))
}

fn millis(at: DateTime<Utc>) -> i64 {
    at.timestamp_millis()
}

/// The outbox port. Every call names one entry, or the due set alone.
#[async_trait]
pub trait OutboxStore: Send + Sync {
    /// Write `entry` and make it due at `due`. `previous` is the reason it waited under before, when it changed: that
    /// member leaves the due set.
    ///
    /// # Errors
    /// [`OutboxError`] when the store did not answer, or the event id cannot be a key.
    async fn put(
        &self,
        entry: &Entry,
        previous: Option<Reason>,
        due: DateTime<Utc>,
        ttl: Duration,
    ) -> Result<(), OutboxError>;

    /// Up to `limit` members due at `now`, the oldest first.
    ///
    /// # Errors
    /// [`OutboxError`].
    async fn due(
        &self,
        now: DateTime<Utc>,
        limit: usize,
    ) -> Result<Vec<(Reason, String)>, OutboxError>;

    /// When the member is due, Unix milliseconds; `None` when it is not in the due set.
    ///
    /// # Errors
    /// [`OutboxError`].
    async fn due_at(&self, reason: Reason, event_id: &str) -> Result<Option<i64>, OutboxError>;

    /// Claim the entry for `hold`: `true` for the one caller that got it.
    ///
    /// # Errors
    /// [`OutboxError`].
    async fn claim(&self, event_id: &str, hold: Duration) -> Result<bool, OutboxError>;

    /// Give a claim back.
    ///
    /// # Errors
    /// [`OutboxError`].
    async fn release(&self, event_id: &str) -> Result<(), OutboxError>;

    /// The entry, or `None`.
    ///
    /// # Errors
    /// [`OutboxError`].
    async fn get(&self, event_id: &str) -> Result<Option<Entry>, OutboxError>;

    /// Delete the entry and its member.
    ///
    /// # Errors
    /// [`OutboxError`].
    async fn remove(&self, reason: Reason, event_id: &str) -> Result<(), OutboxError>;

    /// Delete the member alone, and leave any entry.
    ///
    /// # Errors
    /// [`OutboxError`].
    async fn remove_member(&self, reason: Reason, event_id: &str) -> Result<(), OutboxError>;

    /// How many members wait, by reason.
    ///
    /// # Errors
    /// [`OutboxError`].
    async fn waiting(&self) -> Result<Vec<(Reason, u64)>, OutboxError>;

    /// Delete every entry whose account (owner or member) is `account` (ADR-AG-0001's purge). How many went.
    ///
    /// # Errors
    /// [`OutboxError`].
    async fn purge_account(&self, account: &str) -> Result<u64, OutboxError>;
}

fn tally<'a>(reasons: impl Iterator<Item = &'a Reason>) -> Vec<(Reason, u64)> {
    let mut counts: Vec<(Reason, u64)> = Reason::ALL.iter().map(|r| (*r, 0)).collect();
    for reason in reasons {
        if let Some(count) = counts.iter_mut().find(|(r, _)| r == reason) {
            count.1 += 1;
        }
    }
    counts
}

// ---- memory ----

#[derive(Default)]
struct Held {
    entries: HashMap<String, Entry>,
    due: HashMap<String, i64>,
    claims: HashMap<String, Instant>,
}

/// The memory adapter: tests, and a stand-in that behaves as the Redis one (one claim at a time, the same due order).
#[derive(Default)]
pub struct MemoryOutbox {
    held: Mutex<Held>,
    /// While true, every call fails, as Redis does when it is down.
    pub down: AtomicBool,
}

impl MemoryOutbox {
    /// An empty outbox.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn check(&self) -> Result<(), OutboxError> {
        if self.down.load(Ordering::SeqCst) {
            Err(OutboxError)
        } else {
            Ok(())
        }
    }

    /// Every entry, by event id (a test's view).
    pub async fn entries(&self) -> Vec<Entry> {
        let mut entries: Vec<Entry> = self.held.lock().await.entries.values().cloned().collect();
        entries.sort_by(|a, b| a.batch.event_id.cmp(&b.batch.event_id));
        entries
    }
}

#[async_trait]
impl OutboxStore for MemoryOutbox {
    async fn put(
        &self,
        entry: &Entry,
        previous: Option<Reason>,
        due: DateTime<Utc>,
        _ttl: Duration,
    ) -> Result<(), OutboxError> {
        self.check()?;
        let id = &entry.batch.event_id;
        if !valid_event_id(id) {
            return Err(OutboxError);
        }
        let mut held = self.held.lock().await;
        held.entries.insert(id.clone(), entry.clone());
        held.due.insert(member(entry.reason, id), millis(due));
        if let Some(previous) = previous.filter(|p| *p != entry.reason) {
            held.due.remove(&member(previous, id));
        }
        Ok(())
    }

    async fn due(
        &self,
        now: DateTime<Utc>,
        limit: usize,
    ) -> Result<Vec<(Reason, String)>, OutboxError> {
        self.check()?;
        let held = self.held.lock().await;
        let mut found: Vec<(i64, &String)> = held
            .due
            .iter()
            .filter(|(_, at)| **at <= millis(now))
            .map(|(m, at)| (*at, m))
            .collect();
        found.sort();
        Ok(found
            .into_iter()
            .filter_map(|(_, m)| parse_member(m))
            .take(limit)
            .collect())
    }

    async fn due_at(&self, reason: Reason, event_id: &str) -> Result<Option<i64>, OutboxError> {
        self.check()?;
        Ok(self
            .held
            .lock()
            .await
            .due
            .get(&member(reason, event_id))
            .copied())
    }

    async fn claim(&self, event_id: &str, hold: Duration) -> Result<bool, OutboxError> {
        self.check()?;
        let now = Instant::now();
        let mut held = self.held.lock().await;
        if held.claims.get(event_id).is_some_and(|until| *until > now) {
            return Ok(false);
        }
        held.claims.insert(event_id.to_owned(), now + hold);
        Ok(true)
    }

    async fn release(&self, event_id: &str) -> Result<(), OutboxError> {
        self.check()?;
        self.held.lock().await.claims.remove(event_id);
        Ok(())
    }

    async fn get(&self, event_id: &str) -> Result<Option<Entry>, OutboxError> {
        self.check()?;
        Ok(self.held.lock().await.entries.get(event_id).cloned())
    }

    async fn remove(&self, reason: Reason, event_id: &str) -> Result<(), OutboxError> {
        self.check()?;
        let mut held = self.held.lock().await;
        held.entries.remove(event_id);
        held.due.remove(&member(reason, event_id));
        Ok(())
    }

    async fn remove_member(&self, reason: Reason, event_id: &str) -> Result<(), OutboxError> {
        self.check()?;
        self.held.lock().await.due.remove(&member(reason, event_id));
        Ok(())
    }

    async fn waiting(&self) -> Result<Vec<(Reason, u64)>, OutboxError> {
        self.check()?;
        let held = self.held.lock().await;
        let reasons: Vec<Reason> = held
            .due
            .keys()
            .filter_map(|m| parse_member(m))
            .map(|(reason, _)| reason)
            .collect();
        Ok(tally(reasons.iter()))
    }

    async fn purge_account(&self, account: &str) -> Result<u64, OutboxError> {
        self.check()?;
        let mut held = self.held.lock().await;
        let gone: Vec<(Reason, String)> = held
            .entries
            .values()
            .filter(|e| e.batch.owner == account || e.batch.member == account)
            .map(|e| (e.reason, e.batch.event_id.clone()))
            .collect();
        for (reason, id) in &gone {
            held.entries.remove(id);
            held.due.remove(&member(*reason, id));
        }
        Ok(u64::try_from(gone.len()).unwrap_or(u64::MAX))
    }
}

// ---- Redis ----

/// The Redis adapter, over the response store's connection. One command per call.
pub struct RedisOutbox {
    redis: RedisStore,
    prefix: String,
}

impl RedisOutbox {
    /// An outbox over `redis`, its keys under `prefix`.
    #[must_use]
    pub fn new(redis: RedisStore, prefix: String) -> Self {
        Self { redis, prefix }
    }

    /// The key of an entry: `{prefix}{event_id}`.
    #[must_use]
    pub fn entry_key(&self, event_id: &str) -> String {
        format!("{}{event_id}", self.prefix)
    }

    /// The key of the due set: `{prefix}due`.
    #[must_use]
    pub fn due_key(&self) -> String {
        format!("{}{DUE}", self.prefix)
    }

    fn claim_key(&self, event_id: &str) -> String {
        format!("{}{CLAIM_SUFFIX}", self.entry_key(event_id))
    }

    /// Seconds left on a key (a test reads an entry's TTL back with it).
    ///
    /// # Errors
    /// [`OutboxError`] when Redis did not answer.
    pub async fn ttl(&self, key: &str) -> Result<i64, OutboxError> {
        self.redis.ttl(key).await.map_err(|_| OutboxError)
    }

    async fn zrem(&self, reason: Reason, event_id: &str) -> Result<(), OutboxError> {
        self.redis
            .zrem(&self.due_key(), &member(reason, event_id))
            .await
            .map(|_| ())
            .map_err(|_| OutboxError)
    }
}

#[async_trait]
impl OutboxStore for RedisOutbox {
    async fn put(
        &self,
        entry: &Entry,
        previous: Option<Reason>,
        due: DateTime<Utc>,
        ttl: Duration,
    ) -> Result<(), OutboxError> {
        let id = &entry.batch.event_id;
        if !valid_event_id(id) {
            return Err(OutboxError);
        }
        let bytes = serde_json::to_vec(entry).map_err(|_| OutboxError)?;
        // The entry first, then its member: a member always finds its entry, or the resender drops the member.
        self.redis
            .set_ex(&self.entry_key(id), &bytes, ttl.as_secs().max(1))
            .await
            .map_err(|_| OutboxError)?;
        self.redis
            .zadd(&self.due_key(), millis(due), &member(entry.reason, id))
            .await
            .map_err(|_| OutboxError)?;
        if let Some(previous) = previous.filter(|p| *p != entry.reason) {
            self.zrem(previous, id).await?;
        }
        Ok(())
    }

    async fn due(
        &self,
        now: DateTime<Utc>,
        limit: usize,
    ) -> Result<Vec<(Reason, String)>, OutboxError> {
        let found = self
            .redis
            .zrange_to(&self.due_key(), millis(now), limit)
            .await
            .map_err(|_| OutboxError)?;
        Ok(found.iter().filter_map(|m| parse_member(m)).collect())
    }

    async fn due_at(&self, reason: Reason, event_id: &str) -> Result<Option<i64>, OutboxError> {
        self.redis
            .zscore(&self.due_key(), &member(reason, event_id))
            .await
            .map_err(|_| OutboxError)
    }

    async fn claim(&self, event_id: &str, hold: Duration) -> Result<bool, OutboxError> {
        self.redis
            .claim_px(
                &self.claim_key(event_id),
                u64::try_from(hold.as_millis()).unwrap_or(u64::MAX),
            )
            .await
            .map_err(|_| OutboxError)
    }

    async fn release(&self, event_id: &str) -> Result<(), OutboxError> {
        self.redis
            .delete(&self.claim_key(event_id))
            .await
            .map(|_| ())
            .map_err(|_| OutboxError)
    }

    async fn get(&self, event_id: &str) -> Result<Option<Entry>, OutboxError> {
        match self
            .redis
            .get_bytes(&self.entry_key(event_id))
            .await
            .map_err(|_| OutboxError)?
        {
            Some(bytes) => match serde_json::from_slice(&bytes) {
                Ok(entry) => Ok(Some(entry)),
                // Not an entry this gateway can read: it is not sent, its member goes, and its key ends with its TTL.
                Err(_) => {
                    tracing::error!(
                        event_id = %event_id,
                        "a debit in the outbox cannot be read and is not sent; it is in the usage log"
                    );
                    Ok(None)
                }
            },
            None => Ok(None),
        }
    }

    async fn remove(&self, reason: Reason, event_id: &str) -> Result<(), OutboxError> {
        self.redis
            .delete(&self.entry_key(event_id))
            .await
            .map_err(|_| OutboxError)?;
        self.zrem(reason, event_id).await
    }

    async fn remove_member(&self, reason: Reason, event_id: &str) -> Result<(), OutboxError> {
        self.zrem(reason, event_id).await
    }

    async fn waiting(&self) -> Result<Vec<(Reason, u64)>, OutboxError> {
        let found = self
            .redis
            .zmembers(&self.due_key())
            .await
            .map_err(|_| OutboxError)?;
        let reasons: Vec<Reason> = found
            .iter()
            .filter_map(|m| parse_member(m))
            .map(|(reason, _)| reason)
            .collect();
        Ok(tally(reasons.iter()))
    }

    async fn purge_account(&self, account: &str) -> Result<u64, OutboxError> {
        // A prefix holds no glob character (`valid_key_prefix`). The keys are few: at most what waits for `parkDays`.
        let found = self
            .redis
            .scan_keys(&format!("{}*", self.prefix))
            .await
            .map_err(|_| OutboxError)?;
        let mut removed = 0_u64;
        for key in found {
            let Some(id) = key.strip_prefix(&self.prefix) else {
                continue;
            };
            if !valid_event_id(id) {
                continue; // the due set, a claim, or a key the outbox did not write
            }
            let Some(entry) = self.get(id).await? else {
                continue;
            };
            if entry.batch.owner == account || entry.batch.member == account {
                self.remove(entry.reason, id).await?;
                removed += 1;
            }
        }
        Ok(removed)
    }
}

// ---- the resender ----

/// `budget.treasury.debit.outbox`, resolved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutboxSettings {
    /// How long an entry is sent again before it is given up.
    pub park: Duration,
    /// The prefix of every key.
    pub prefix: String,
}

impl Default for OutboxSettings {
    fn default() -> Self {
        Self {
            park: Duration::from_secs(DEFAULT_PARK_DAYS * 24 * 60 * 60),
            prefix: DEFAULT_PREFIX.to_owned(),
        }
    }
}

/// The outbox as the queue and the resender use it. Cheap to clone.
#[derive(Clone)]
pub struct Outbox {
    store: Arc<dyn OutboxStore>,
    settings: OutboxSettings,
}

impl std::fmt::Debug for Outbox {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Outbox")
            .field("settings", &self.settings)
            .finish_non_exhaustive()
    }
}

impl Outbox {
    /// `store` with `settings`.
    #[must_use]
    pub fn new(store: Arc<dyn OutboxStore>, settings: OutboxSettings) -> Self {
        Self { store, settings }
    }

    /// The store.
    #[must_use]
    pub fn store(&self) -> &Arc<dyn OutboxStore> {
        &self.store
    }

    /// The Redis TTL of an entry written at `now`: what is left of `parkDays`, and a day.
    fn ttl(&self, entry: &Entry, now: DateTime<Utc>) -> Duration {
        let ends = entry.spilled_at + self.settings.park + TTL_MARGIN;
        (ends - now)
            .to_std()
            .unwrap_or(Duration::ZERO)
            .max(Duration::from_secs(60))
    }

    /// When `parkDays` ends for `entry`.
    fn park_ends(&self, entry: &Entry) -> DateTime<Utc> {
        entry.spilled_at + self.settings.park
    }

    /// Write a new entry for `batch`. `true` when it is in the outbox: counted `spilled` and logged. `false` when the
    /// store did not answer; the caller counts and logs the loss.
    pub async fn spill(
        &self,
        telemetry: &Telemetry,
        batch: Batch,
        reason: Reason,
        rule: Option<String>,
    ) -> bool {
        let now = Utc::now();
        let entry = Entry::new(batch, reason, rule, now);
        let due = entry.first_due(now);
        match self
            .store
            .put(&entry, None, due, self.ttl(&entry, now))
            .await
        {
            Ok(()) => {
                telemetry.debit_outcome("spilled");
                tracing::warn!(
                    event_id = %entry.batch.event_id,
                    reason = reason.word(),
                    rule = entry.rule.as_deref().unwrap_or(""),
                    "a debit went to the outbox and is sent again from there"
                );
                true
            }
            Err(OutboxError) => false,
        }
    }

    /// Delete an account's entries (ADR-AG-0001's purge). How many went.
    ///
    /// # Errors
    /// [`OutboxError`].
    pub async fn purge_account(&self, account: &str) -> Result<u64, OutboxError> {
        self.store.purge_account(account).await
    }
}

/// What one look at the outbox did, for a test and the log.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Pass {
    /// Entries adam-treasury took (`recorded` or `replayed`).
    pub recorded: usize,
    /// Entries refused again.
    pub refused: usize,
    /// Entries adam-treasury did not answer for, moved to a later time.
    pub retried: usize,
    /// Entries given up after `parkDays`.
    pub expired: usize,
    /// Members another replica held, or that were no longer due.
    pub skipped: usize,
}

impl Pass {
    fn add(&mut self, other: Self) {
        self.recorded += other.recorded;
        self.refused += other.refused;
        self.retried += other.retried;
        self.expired += other.expired;
        self.skipped += other.skipped;
    }
}

/// The resender of one replica.
#[derive(Clone)]
pub struct Resender {
    outbox: Outbox,
    billing: Arc<dyn Billing>,
    telemetry: Telemetry,
    debit: DebitSettings,
}

impl Resender {
    /// A resender over `outbox`, sending to `billing` with the queue's backoff and concurrency.
    #[must_use]
    pub fn new(
        outbox: Outbox,
        billing: Arc<dyn Billing>,
        telemetry: Telemetry,
        debit: DebitSettings,
    ) -> Self {
        Self {
            outbox,
            billing,
            telemetry,
            debit,
        }
    }

    /// Run on the current runtime for the life of the process: a look every [`POLL`], a count every [`COUNT_EVERY`].
    pub fn spawn(self) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let mut counted = tokio::time::Instant::now()
                .checked_sub(COUNT_EVERY)
                .unwrap_or_else(tokio::time::Instant::now);
            loop {
                self.pass(Utc::now()).await;
                if counted.elapsed() >= COUNT_EVERY {
                    self.count().await;
                    counted = tokio::time::Instant::now();
                }
                tokio::time::sleep(POLL).await;
            }
        })
    }

    /// Report how many entries wait, by reason (`llm_debit_outbox`). Every replica reports the same numbers.
    pub async fn count(&self) {
        match self.outbox.store.waiting().await {
            Ok(counts) => {
                for (reason, waiting) in counts {
                    self.telemetry.debit_outbox(reason.word(), waiting);
                }
            }
            Err(OutboxError) => {
                tracing::warn!("the debit outbox did not answer a count; it is asked again");
            }
        }
    }

    /// Send what is due at `now`, until nothing more is. A store that does not answer ends the pass; the next one tries
    /// again.
    pub async fn pass(&self, now: DateTime<Utc>) -> Pass {
        let mut total = Pass::default();
        loop {
            let due = match self.outbox.store.due(now, BATCH).await {
                Ok(due) => due,
                Err(OutboxError) => {
                    // Each second while Redis is down: the count's warning (every 15 s) says so.
                    tracing::debug!("the debit outbox did not answer; it is asked again");
                    return total;
                }
            };
            if due.is_empty() {
                return total;
            }
            let taken = due.len();
            let done = Arc::new(Mutex::new(Pass::default()));
            futures_util::stream::iter(due)
                .for_each_concurrent(self.debit.concurrency.max(1), |(reason, id)| {
                    let done = done.clone();
                    async move {
                        let one = self.one(reason, &id, now).await;
                        done.lock().await.add(one);
                    }
                })
                .await;
            let done = *done.lock().await;
            total.add(done);
            // Members held by another replica stay due: stop rather than read them again in this pass.
            if done.skipped == taken || taken < BATCH {
                return total;
            }
        }
    }

    /// One due member: claim it, send it once, and delete, move or give it up.
    async fn one(&self, reason: Reason, id: &str, now: DateTime<Utc>) -> Pass {
        let store = &self.outbox.store;
        let skipped = Pass {
            skipped: 1,
            ..Pass::default()
        };
        match store.claim(id, CLAIM).await {
            Ok(true) => {}
            Ok(false) | Err(OutboxError) => return skipped,
        }
        let done = self.claimed(reason, id, now).await.unwrap_or_else(|OutboxError| {
            tracing::warn!(event_id = %id, "the debit outbox did not answer; the entry is tried again");
            skipped
        });
        // A release that fails leaves the claim to expire.
        let _ = store.release(id).await;
        done
    }

    async fn claimed(
        &self,
        reason: Reason,
        id: &str,
        now: DateTime<Utc>,
    ) -> Result<Pass, OutboxError> {
        let store = &self.outbox.store;
        let skipped = Pass {
            skipped: 1,
            ..Pass::default()
        };
        // Another replica may have sent or moved it between the look and the claim.
        if store
            .due_at(reason, id)
            .await?
            .is_none_or(|at| at > millis(now))
        {
            return Ok(skipped);
        }
        let entry = match store.get(id).await? {
            Some(entry) if entry.reason == reason => entry,
            // A member without its entry, or left from an earlier reason (a `put` writes the new member before it
            // drops the old one): only the member goes.
            _ => {
                store.remove_member(reason, id).await?;
                return Ok(skipped);
            }
        };
        if now >= self.outbox.park_ends(&entry) {
            store.remove(reason, id).await?;
            self.telemetry.debit_outcome("expired");
            tracing::error!(
                event_id = %id,
                reason = reason.word(),
                rule = entry.rule.as_deref().unwrap_or(""),
                "a debit waited out parkDays in the outbox and is given up; it is in the usage log"
            );
            return Ok(Pass {
                expired: 1,
                ..Pass::default()
            });
        }
        let batch = &entry.batch;
        match self
            .billing
            .record_usage(&batch.caller(), &batch.usage())
            .await
        {
            Ok(recorded) => {
                store.remove(reason, id).await?;
                self.telemetry
                    .debit_outcome(if recorded.accepted == 0 && recorded.replayed > 0 {
                        "replayed"
                    } else {
                        "recorded"
                    });
                tracing::info!(
                    event_id = %id,
                    reason = reason.word(),
                    rule = entry.rule.as_deref().unwrap_or(""),
                    "a debit from the outbox reached adam-treasury"
                );
                Ok(Pass {
                    recorded: 1,
                    ..Pass::default()
                })
            }
            Err(error) if error.class() == ErrorClass::Unavailable => {
                let mut moved = entry.clone();
                moved.attempts = moved.attempts.saturating_add(1);
                let wait = with_jitter(self.backoff(moved.attempts), id);
                let due = self.next(&moved, now, wait);
                store
                    .put(&moved, None, due, self.outbox.ttl(&moved, now))
                    .await?;
                self.telemetry.debit_retry();
                tracing::warn!(
                    event_id = %id,
                    reason = reason.word(),
                    rule = moved.rule.as_deref().unwrap_or(""),
                    class = error.word(),
                    "adam-treasury did not take a debit from the outbox; it is sent again later"
                );
                Ok(Pass {
                    retried: 1,
                    ..Pass::default()
                })
            }
            Err(error) => {
                let mut moved = entry.clone();
                moved.refusals = moved.refusals.saturating_add(1);
                moved.reason = Reason::Refused;
                if let Some(rule) = error.rule() {
                    moved.rule = Some(rule.to_owned());
                }
                let wait = if moved.refusals <= 1 {
                    FIRST_REFUSAL_WAIT
                } else {
                    REFUSAL_WAIT
                };
                let due = self.next(&moved, now, wait);
                store
                    .put(&moved, Some(reason), due, self.outbox.ttl(&moved, now))
                    .await?;
                self.telemetry.debit_outcome("refused");
                tracing::error!(
                    event_id = %id,
                    rule = moved.rule.as_deref().unwrap_or(""),
                    class = error.word(),
                    "adam-treasury refused a debit from the outbox; it is sent again after the wait: check the price book and the account"
                );
                Ok(Pass {
                    refused: 1,
                    ..Pass::default()
                })
            }
        }
    }

    /// The queue's backoff for the `attempts`th miss: `initialBackoffMs` doubled each time, at most `maxBackoffMs`.
    fn backoff(&self, attempts: u32) -> Duration {
        let doublings = attempts.saturating_sub(1).min(31);
        self.debit
            .initial_backoff
            .saturating_mul(1_u32 << doublings)
            .min(self.debit.max_backoff)
    }

    /// `now + wait`, but never past the end of `parkDays`, so the entry is given up on time.
    fn next(&self, entry: &Entry, now: DateTime<Utc>, wait: Duration) -> DateTime<Utc> {
        let wanted = chrono::Duration::from_std(wait).map_or(now, |wait| now + wait);
        wanted.min(self.outbox.park_ends(entry))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn empty_batch(id: &str) -> Batch {
        Batch {
            budget: None,
            event_id: id.to_owned(),
            owner: String::new(),
            member: String::new(),
            model: String::new(),
            occurred_at: DateTime::<Utc>::UNIX_EPOCH,
            meters: Vec::new(),
        }
    }

    #[test]
    fn a_member_names_its_reason_and_event_id_and_nothing_else_parses() {
        assert_eq!(
            parse_member("refused:0194f2c4-aaaa"),
            Some((Reason::Refused, "0194f2c4-aaaa".to_owned()))
        );
        for bad in [
            "refused",
            "lost:e1",
            "dropped:",
            "dropped:a#claim",
            "stopped:due",
            "dropped:a:b",
        ] {
            assert!(parse_member(bad).is_none(), "{bad}");
        }
        assert_eq!(member(Reason::Dropped, "e1"), "dropped:e1");
    }

    #[test]
    fn a_refusal_waits_an_hour_and_the_rest_are_due_at_once() {
        let now = Utc::now();
        let batch = empty_batch("e1");
        assert_eq!(
            Entry::new(batch.clone(), Reason::Refused, None, now).first_due(now),
            now + FIRST_REFUSAL_WAIT
        );
        assert_eq!(
            Entry::new(batch.clone(), Reason::Dropped, None, now).first_due(now),
            now
        );
        assert_eq!(Entry::new(batch, Reason::Stopped, None, now).refusals, 0);
    }
}
