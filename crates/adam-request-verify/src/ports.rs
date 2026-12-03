//! The boundaries of the edge (ADR-0009: every boundary is a trait with a testkit, and the implementation is chosen at build
//! time). Nothing about Redis appears in a signature here.
//!
//! The edge keeps nothing in memory that decides: a certificate record, a revocation and a replay claim all live in the store,
//! so any replica can handle any request. A cache in front of a port may only make a call faster.

use std::time::Duration;

use async_trait::async_trait;

use crate::error::StoreError;

/// What the store knows about one `kid`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Lookup {
    /// The sealed record's bytes, if there is one (`cert:<kid>`).
    pub sealed: Option<Vec<u8>>,
}

/// A fixed window of a rate counter: the seconds since the epoch divided by its length. Two replicas whose clocks agree to the
/// second count into the same window; a counter belongs to one window and is never reused, so it needs no atomic reset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Window {
    /// `now / secs`.
    pub index: u64,
    /// The window's length in seconds, at least 1.
    pub secs: u64,
}

impl Window {
    /// The window `now` (seconds since the epoch) falls in.
    #[must_use]
    pub fn at(now: i64, secs: u64) -> Self {
        let secs = secs.max(1);
        Self {
            index: u64::try_from(now).unwrap_or(0) / secs,
            secs,
        }
    }

    /// The first second of the next window: a limit hit now holds until then.
    #[must_use]
    pub fn end(self) -> i64 {
        i64::try_from((self.index + 1).saturating_mul(self.secs)).unwrap_or(i64::MAX)
    }
}

/// The key whose request is being counted, with the window to count it in.
#[derive(Clone, Copy, Debug)]
pub struct KeyHit<'a> {
    /// The request key's id.
    pub kid: &'a [u8],
    /// The window.
    pub window: Window,
}

/// What claiming a replay key says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Claim {
    /// Whether this call made the claim. `false`: the key was already there, so this is a replay.
    pub fresh: bool,
    /// Whether `deny:sub:<sub>` is set: the person is blocked.
    pub sub_denied: bool,
    /// Whether `deny:{<sub>}:kid:<kid hex>` is set: this key is revoked. It lives in the person's slot, so the same round
    /// trip answers it.
    pub kid_denied: bool,
    /// How many requests this key has made in the window, this one included.
    pub key_hits: u64,
}

/// The sealed records and the revocation lists. One round trip answers both questions about a `kid`.
#[async_trait]
pub trait CredentialStore: Send + Sync {
    /// The record for `kid`, and whether the `kid` is denied.
    ///
    /// # Errors
    /// [`StoreError`] when the store does not answer. The edge then refuses (fail closed).
    async fn lookup(&self, kid: &[u8]) -> Result<Lookup, StoreError>;

    /// Whether the store answers at all (the readiness probe).
    ///
    /// # Errors
    /// [`StoreError`] when it does not.
    async fn ping(&self) -> Result<(), StoreError>;
}

/// The replay claims. A claim is `SET NX` with a time to live equal to the credential's remaining validity, so the set
/// never holds a claim longer than the credential could be replayed.
#[async_trait]
pub trait ReplayStore: Send + Sync {
    /// Claim `id` for `ttl`, and say in the same round trip whether `sub` is denied, whether `key.kid` is denied and how many
    /// requests the key has made in `key.window` (this one counted). All four keys carry the person's hash tag, so one round
    /// trip is enough, on a cluster too.
    ///
    /// # Errors
    /// [`StoreError`] when the store does not answer.
    async fn claim(
        &self,
        id: &[u8],
        ttl: Duration,
        sub: &str,
        key: KeyHit<'_>,
    ) -> Result<Claim, StoreError>;

    /// Claim a WebSocket ticket and take the connection's seat, in one atomic round trip (ADR-0068, amended 2026-12-02). It
    /// answers what [`ReplayStore::claim`] answers, and it counts the open connections of the key and of the person after it
    /// drops the entries whose lease ended. It writes the claim and the seat only when the ticket is fresh, nobody is denied,
    /// the key is within `caps.key_requests` and both counts are under their caps. A refused ticket is therefore not spent:
    /// the client may come back with it. The key's request counter counts every call, as a claim does.
    ///
    /// # Errors
    /// [`StoreError`] when the store does not answer.
    async fn claim_connection(&self, ticket: TicketClaim<'_>) -> Result<Opened, StoreError>;

    /// Whether `deny:sub:{<sub>}` or `deny:{<sub>}:kid:<kid hex>` is set, and move the seat's lease to `lease.until`, in one
    /// round trip. An open WebSocket asks it every `limits.wsRecheckSecs`, so a revocation reaches a connection that is
    /// already open and its seat stays taken while it lives. A seat that is no longer there is not taken again.
    ///
    /// # Errors
    /// [`StoreError`] when the store does not answer. An open WebSocket then stays open (it is not cut by a Redis outage).
    async fn renew_connection(&self, seat: Seat<'_>, lease: Lease) -> Result<bool, StoreError>;

    /// Give the seat back: the connection closed.
    ///
    /// # Errors
    /// [`StoreError`] when the store does not answer. The lease then frees the seat.
    async fn release_connection(&self, seat: Seat<'_>) -> Result<(), StoreError>;

    /// Whether `deny:sub:{<sub>}` or `deny:{<sub>}:kid:<kid hex>` is set, and nothing else: no claim, no count. A check of a
    /// credential that is meant to be used again (a prompt envelope) asks it.
    ///
    /// # Errors
    /// [`StoreError`] when the store does not answer. The caller then refuses (fail closed).
    async fn denied(&self, sub: &str, kid: &[u8]) -> Result<bool, StoreError>;
}

/// One WebSocket connection's seat: an entry in the key's set and one in the person's set, both in the person's slot.
#[derive(Clone, Copy, Debug)]
pub struct Seat<'a> {
    /// The person.
    pub sub: &'a str,
    /// The key that opened the connection.
    pub kid: &'a [u8],
    /// The connection's id: one per ticket, so one per connection.
    pub connection: &'a [u8],
}

/// How long a seat holds without news from its connection. An edge that crashes leaks its seats for at most one lease.
#[derive(Clone, Copy, Debug)]
pub struct Lease {
    /// The edge's clock, seconds since the epoch. An entry whose lease ended at or before it is dropped before a count.
    pub now: i64,
    /// When this seat's lease ends: the earlier of the connection's end and `now` plus the lease's length.
    pub until: i64,
    /// The lease's length, seconds. The sets live twice as long after their last write, so nothing is left behind.
    pub secs: u64,
}

/// The limits a ticket's claim is checked against.
#[derive(Clone, Copy, Debug)]
pub struct Caps {
    /// The most requests a key may make in the window (`limits.keyRequestsPerWindow`).
    pub key_requests: u64,
    /// The most open connections of one key (`limits.keyConnections`).
    pub key_connections: u64,
    /// The most open connections of one person, over all their keys (`limits.accountConnections`).
    pub account_connections: u64,
}

/// What [`ReplayStore::claim_connection`] needs.
#[derive(Clone, Copy, Debug)]
pub struct TicketClaim<'a> {
    /// The replay claim's id.
    pub id: &'a [u8],
    /// How long the claim lives.
    pub ttl: Duration,
    /// The window the key's request is counted in.
    pub window: Window,
    /// The seat to take.
    pub seat: Seat<'a>,
    /// Its lease.
    pub lease: Lease,
    /// The caps.
    pub caps: Caps,
}

/// What claiming a ticket says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Opened {
    /// The replay claim, the two denials and the key's request count. `fresh` is whether the ticket had not been claimed.
    pub claim: Claim,
    /// The key's open connections before this one, expired leases left out.
    pub key_connections: u64,
    /// The person's open connections before this one, expired leases left out.
    pub account_connections: u64,
    /// Whether the claim and the seat were written: every check passed.
    pub admitted: bool,
}

/// The per-address counters.
#[async_trait]
pub trait RateStore: Send + Sync {
    /// Count one request from `bucket` in `window` and return how many the bucket has made there, this one included. The
    /// edge asks while it asks for the record, so the answer costs no extra wait.
    ///
    /// # Errors
    /// [`StoreError`] when the store does not answer.
    async fn hit_address(&self, bucket: &str, window: Window) -> Result<u64, StoreError>;

    /// Count one request of person `sub` on route `route` in `window`, and return how many they have made there, this one
    /// included (a route's `accountRequestsPerWindow`, ADR-0077). Asked after the credential has passed, so only the
    /// person's own requests count against them.
    ///
    /// # Errors
    /// [`StoreError`] when the store does not answer.
    async fn hit_account(&self, sub: &str, route: &str, window: Window) -> Result<u64, StoreError>;
}

/// The bucket an address is counted in: an IPv4 address as it is, an IPv6 address as its /64, because one subscriber holds a
/// whole /64 and could otherwise spread a flood over 2^64 addresses.
#[must_use]
pub fn address_bucket(ip: std::net::IpAddr) -> String {
    match ip {
        std::net::IpAddr::V4(v4) => v4.to_string(),
        std::net::IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return v4.to_string();
            }
            let o = v6.octets();
            format!("{}/64", hex::encode(&o[..8]))
        }
    }
}

/// Seconds since the epoch.
pub trait Clock: Send + Sync {
    /// Now.
    fn now(&self) -> i64;
}

/// The system clock.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
    }
}
