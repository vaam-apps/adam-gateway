//! The cap on a person's metered calls in flight (ADR-AG-0004, option B): `budget.maxInFlight`, 4 by default.
//!
//! The balance check (`getAllowed`) answers before the call's cost is known, and the debit lands after the call. Every call
//! a person starts before their first debit lands sees the same balance. The cap bounds how many such calls one person can
//! have open at once, so the overdraft is at most the cost of `maxInFlight` calls. It does not bound one long call.
//!
//! * **Where it is checked.** After the model's rate limit and before the balance check, in [`crate::api::admit`], the front
//!   step of every metered call: a create on the Responses front door (streamed, whole, compact or `background: true`),
//!   Anthropic's Messages, Chat Completions, and each `response.create` of the WebSocket mode. A call over the cap is a 429
//!   `too_many_in_flight` and reaches neither adam-treasury nor the provider. A call that is not metered (the model list, an
//!   input token count, a read or cancel of a stored response) takes no slot.
//! * **When the slot is given back.** When the call's usage event has gone to the usage sink, which puts the debit on its
//!   queue first ([`crate::debit::DebitingSink`]). A call that ends without a debit gives it back when it ends: a refusal
//!   after this step (the balance), a provider error, a stream the provider cut, a caller that left, a background response
//!   that is cancelled or stopped. Every one of them drops the [`Slot`], and the drop gives it back. A background response
//!   holds its slot until its task ends, not until its create was answered.
//! * **Leases.** The count is a Redis sorted set per person, `<limits.redis.keyPrefix>inflight:{<account>}`, one member per
//!   call, scored by the end of its lease. A slot's task renews the lease every third of [`LEASE_SECS`] while the call
//!   runs. A replica that dies leaks its slots for at most one lease: the next take drops the leases that ended. A plain
//!   `INCR`/`DECR` counter could not tell a leaked slot from a live one, and a TTL that every call refreshes would never
//!   fire for a person who keeps calling.
//! * **Fail closed.** The counter is in the Redis of the rate limits (`limits.redis`) and fails as they do: a Redis that
//!   does not answer refuses the call 503 `rate_limit_unavailable`. A renewal or a release that fails does not cut the
//!   call; the lease frees the slot at its end.

use std::sync::Arc;
use std::time::Duration;

use crate::redis_store::RedisStore;
use adam_request_verify::error::StoreError;
use adam_request_verify::ports::{Clock, Lease};
use async_trait::async_trait;
use tokio::sync::oneshot;

use crate::error::GatewayError;
use crate::identity::Caller;

/// The default of `budget.maxInFlight`.
pub const DEFAULT_MAX_IN_FLIGHT: u64 = 4;

/// The highest `budget.maxInFlight` a file may set.
pub const MAX_IN_FLIGHT_LIMIT: u64 = 1000;

/// How long a slot holds without a renewal, seconds. A replica that dies leaks its slots for at most this long.
pub const LEASE_SECS: u64 = 60;

/// The store of the slots. Its adapter for a deployment is [`RedisInFlight`]; the testkit has an in-memory one.
#[async_trait]
pub trait InFlightStore: Send + Sync {
    /// Take slot `slot` of `account` for `lease` when the account holds fewer than `max` slots whose lease has not ended.
    /// Atomic: two replicas that race cannot both take the last slot. Answers whether it was taken.
    ///
    /// # Errors
    /// [`StoreError`] when the store does not answer. The call is then refused (fail closed).
    async fn take(
        &self,
        account: &str,
        slot: &str,
        lease: Lease,
        max: u64,
    ) -> Result<bool, StoreError>;

    /// Move the slot's lease to `lease.until`, if the slot is still held.
    ///
    /// # Errors
    /// [`StoreError`] when the store does not answer. The lease then runs to its end.
    async fn renew(&self, account: &str, slot: &str, lease: Lease) -> Result<(), StoreError>;

    /// Give the slot back.
    ///
    /// # Errors
    /// [`StoreError`] when the store does not answer. The lease then frees the slot at its end.
    async fn release(&self, account: &str, slot: &str) -> Result<(), StoreError>;
}

/// The Redis adapter: a lease set per account in the Redis of the rate limits (`limits.redis`), with their key prefix.
pub struct RedisInFlight {
    redis: RedisStore,
    prefix: String,
}

impl RedisInFlight {
    /// Slots in `redis`, under `prefix` (`limits.redis.keyPrefix`).
    #[must_use]
    pub fn new(redis: RedisStore, prefix: String) -> Self {
        Self { redis, prefix }
    }

    /// `<prefix>inflight:{<account>}`: the account's slots, in the account's own cluster slot.
    #[must_use]
    pub fn key(&self, account: &str) -> String {
        key(&self.prefix, account)
    }
}

/// `<prefix>inflight:{<account>}`.
#[must_use]
pub fn key(prefix: &str, account: &str) -> String {
    format!("{prefix}inflight:{{{account}}}")
}

#[async_trait]
impl InFlightStore for RedisInFlight {
    async fn take(
        &self,
        account: &str,
        slot: &str,
        lease: Lease,
        max: u64,
    ) -> Result<bool, StoreError> {
        let (_, taken) = self
            .redis
            .take_lease(&self.key(account), slot, lease, max)
            .await?;
        Ok(taken)
    }

    async fn renew(&self, account: &str, slot: &str, lease: Lease) -> Result<(), StoreError> {
        self.redis
            .renew_lease(&self.key(account), slot, lease)
            .await
            .map(|_| ())
    }

    async fn release(&self, account: &str, slot: &str) -> Result<(), StoreError> {
        self.redis.drop_lease(&self.key(account), slot).await
    }
}

/// The cap: the most slots, the store and its clock.
pub struct InFlight {
    max: u64,
    project_max: u64,
    lease_secs: u64,
    store: Arc<dyn InFlightStore>,
    clock: Arc<dyn Clock>,
}

impl InFlight {
    /// A cap of `max` slots per account over `store`, each lease [`LEASE_SECS`] long.
    #[must_use]
    pub fn new(max: u64, store: Arc<dyn InFlightStore>, clock: Arc<dyn Clock>) -> Self {
        Self {
            max,
            project_max: crate::project::config::DEFAULT_MAX_IN_FLIGHT,
            lease_secs: LEASE_SECS,
            store,
            clock,
        }
    }

    /// The same with at most `max` calls at once for one shared project, all its members together (`projects.maxInFlight`).
    #[must_use]
    pub fn with_project_max(mut self, max: u64) -> Self {
        self.project_max = max;
        self
    }

    /// The same with leases of `secs` (at least 1), for a test.
    #[must_use]
    pub fn with_lease_secs(mut self, secs: u64) -> Self {
        self.lease_secs = secs.max(1);
        self
    }

    /// The most slots one account holds.
    #[must_use]
    pub fn max(&self) -> u64 {
        self.max
    }

    fn lease(clock: &dyn Clock, secs: u64) -> Lease {
        let now = clock.now();
        Lease {
            now,
            until: now.saturating_add(i64::try_from(secs).unwrap_or(i64::MAX)),
            secs,
        }
    }

    /// Take a slot for `caller`'s call, or refuse the call. A call of a shared project takes one of the project's too: many
    /// members who start at once all see the same spend, and the owner pays for all of them.
    ///
    /// # Errors
    /// [`GatewayError::TooManyInFlight`] when the account holds `max` slots; [`GatewayError::ProjectBusy`] when the project holds
    /// its own; [`GatewayError::LimitUnavailable`] when the store does not answer (fail closed).
    pub async fn admit(&self, caller: &Caller) -> Result<Slots, GatewayError> {
        let mut slots = Slots::default();
        slots.push(
            self.take(&caller.account_id, self.max)
                .await?
                .ok_or(GatewayError::TooManyInFlight { max: self.max })?,
        );
        if let Some(call) = &caller.project {
            let holder = format!("{}{}", crate::identity::PROJECT_SCOPE, call.pledge.project);
            slots.push(self.take(&holder, self.project_max).await?.ok_or(
                GatewayError::ProjectBusy {
                    max: self.project_max,
                },
            )?);
        }
        Ok(slots)
    }

    /// Take a slot under `holder`, or `None` when it holds `max` already.
    ///
    /// # Errors
    /// [`GatewayError::LimitUnavailable`] when the store does not answer (fail closed).
    async fn take(&self, holder: &str, max: u64) -> Result<Option<Slot>, GatewayError> {
        let id = uuid::Uuid::new_v4().simple().to_string();
        let lease = Self::lease(self.clock.as_ref(), self.lease_secs);
        let taken = self
            .store
            .take(holder, &id, lease, max)
            .await
            .map_err(|_| GatewayError::LimitUnavailable)?;
        Ok(taken.then(|| {
            Slot::hold(
                Arc::clone(&self.store),
                Arc::clone(&self.clock),
                holder.to_owned(),
                id,
                self.lease_secs,
            )
        }))
    }
}

/// The default of `providers[].busyRetryAfterSecs`, seconds.
pub const DEFAULT_BUSY_RETRY_AFTER_SECS: u64 = 5;

/// The highest `providers[].maxConcurrent` a file may set.
pub const MAX_CONCURRENT_LIMIT: u64 = 10_000;

/// The cap on one provider's calls in flight (`providers[].maxConcurrent`, ADR-AG-NNNN, proposed): the slots of one provider
/// are counted with the same leases as a person's, under a key of their own, so every replica that shares the Redis shares the
/// count. A call over the cap is a 429 `model_busy` before the provider is asked.
pub struct ProviderCap {
    provider: String,
    flight: InFlight,
    retry_after: u64,
}

impl ProviderCap {
    /// A cap of `max` calls at once on `provider`, counted in `store`, that tells a refused caller to wait `retry_after`
    /// seconds.
    #[must_use]
    pub fn new(
        provider: String,
        max: u64,
        retry_after: u64,
        store: Arc<dyn InFlightStore>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            provider,
            flight: InFlight::new(max, store, clock),
            retry_after,
        }
    }

    /// The same with leases of `secs` (at least 1), for a test.
    #[must_use]
    pub fn with_lease_secs(mut self, secs: u64) -> Self {
        self.flight = self.flight.with_lease_secs(secs);
        self
    }

    /// Take a slot of the provider for a call to `model`, or refuse the call.
    ///
    /// # Errors
    /// [`GatewayError::ModelBusy`] when the provider holds `max` slots; [`GatewayError::LimitUnavailable`] when the store does
    /// not answer (fail closed).
    pub async fn admit(&self, model: &str) -> Result<Slot, GatewayError> {
        self.flight
            .take(&self.provider, self.flight.max)
            .await?
            .ok_or_else(|| GatewayError::ModelBusy {
                model: model.to_owned(),
                retry_after: self.retry_after,
            })
    }
}

/// The slots one call holds: the person's, the project's if it has one, and the provider's. Dropping them gives them back, on every path.
#[derive(Debug, Default)]
pub struct Slots(Vec<Slot>);

impl From<Option<Slot>> for Slots {
    fn from(slot: Option<Slot>) -> Self {
        Self(slot.into_iter().collect())
    }
}

impl Slots {
    /// Hold what `other` holds too.
    pub fn extend(&mut self, other: Self) {
        self.0.extend(other.0);
    }

    /// Hold `slot` too.
    pub fn push(&mut self, slot: Slot) {
        self.0.push(slot);
    }
}

/// One call's slot. A task renews its lease while it lives; dropping it gives the slot back, on every path.
#[derive(Debug)]
pub struct Slot {
    _held: oneshot::Sender<()>,
}

impl Slot {
    fn hold(
        store: Arc<dyn InFlightStore>,
        clock: Arc<dyn Clock>,
        account: String,
        id: String,
        lease_secs: u64,
    ) -> Self {
        let (held, mut dropped) = oneshot::channel::<()>();
        let every = Duration::from_secs((lease_secs / 3).max(1));
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval_at(tokio::time::Instant::now() + every, every);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    // The sender is never used: its drop is the signal.
                    _ = &mut dropped => break,
                    _ = ticker.tick() => {
                        let lease = InFlight::lease(clock.as_ref(), lease_secs);
                        if store.renew(&account, &id, lease).await.is_err() {
                            tracing::warn!("a slot of the in-flight cap could not be renewed; its lease runs to its end");
                        }
                    }
                }
            }
            if store.release(&account, &id).await.is_err() {
                tracing::warn!(
                    "a slot of the in-flight cap could not be given back; its lease frees it"
                );
            }
        });
        Self { _held: held }
    }
}
