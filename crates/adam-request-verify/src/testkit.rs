//! The testkit of the edge's ports: in-memory fakes, and the conformance suite every adapter of [`CredentialStore`] and
//! [`ReplayStore`] must pass (the Redis adapter runs it against a real Redis).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::Mutex;

use crate::error::StoreError;
use crate::ports::{
    Caps, Claim, Clock, CredentialStore, KeyHit, Lease, Lookup, Opened, RateStore, ReplayStore,
    Seat, TicketClaim, Window,
};

/// A clock a test moves.
#[derive(Debug, Default)]
pub struct FixedClock(AtomicI64);

impl FixedClock {
    /// A clock at `now`.
    #[must_use]
    pub fn at(now: i64) -> Arc<Self> {
        Arc::new(Self(AtomicI64::new(now)))
    }

    /// Move to `now`.
    pub fn set(&self, now: i64) {
        self.0.store(now, Ordering::SeqCst);
    }
}

impl Clock for FixedClock {
    fn now(&self) -> i64 {
        self.0.load(Ordering::SeqCst)
    }
}

/// A person, a key and a window: what one counter counts.
type KeyWindow = (String, Vec<u8>, u64);

/// One open connection's seat: its key and the end of its lease.
#[derive(Clone, Debug)]
struct Held {
    kid: Vec<u8>,
    until: i64,
}

/// The seats, by person and connection id.
type Seats = HashMap<String, HashMap<Vec<u8>, Held>>;

/// An in-memory store that implements the three ports. Its claims never expire (a test does not wait).
#[derive(Debug, Default)]
pub struct MemoryStore {
    records: Mutex<HashMap<Vec<u8>, Vec<u8>>>,
    denied_person_kids: Mutex<HashSet<(String, Vec<u8>)>>,
    denied_subs: Mutex<HashSet<String>>,
    claims: Mutex<HashSet<Vec<u8>>>,
    key_hits: Mutex<HashMap<KeyWindow, u64>>,
    address_hits: Mutex<HashMap<(String, u64), u64>>,
    account_hits: Mutex<HashMap<(String, String, u64), u64>>,
    seats: Mutex<Seats>,
    lookups: Mutex<HashMap<Vec<u8>, u64>>,
    claim_calls: AtomicU64,
    address_calls: AtomicU64,
    down: AtomicBool,
}

impl MemoryStore {
    /// An empty store.
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Put a sealed record under `kid`.
    pub async fn put(&self, kid: &[u8], sealed: &[u8]) {
        self.records
            .lock()
            .await
            .insert(kid.to_vec(), sealed.to_vec());
    }

    /// Set `deny:{<sub>}:kid:<kid>`: the key is revoked, in the person's slot.
    pub async fn deny_kid(&self, sub: &str, kid: &[u8]) {
        self.denied_person_kids
            .lock()
            .await
            .insert((sub.to_owned(), kid.to_vec()));
    }

    /// Set `deny:sub:<sub>`.
    pub async fn deny_sub(&self, sub: &str) {
        self.denied_subs.lock().await.insert(sub.to_owned());
    }

    /// Make every call fail, as a Redis that is gone.
    pub fn set_down(&self, down: bool) {
        self.down.store(down, Ordering::SeqCst);
    }

    /// Whether `id` has been claimed.
    pub async fn claimed(&self, id: &[u8]) -> bool {
        self.claims.lock().await.contains(id)
    }

    /// How many times `kid` was looked up: what a negative cache must keep at one per period.
    pub async fn lookups_of(&self, kid: &[u8]) -> u64 {
        self.lookups.lock().await.get(kid).copied().unwrap_or(0)
    }

    /// Every lookup, of any key.
    pub async fn lookups_total(&self) -> u64 {
        self.lookups.lock().await.values().sum()
    }

    /// How many claims were made (each is one round trip, with the key's counter in it).
    pub fn claim_calls(&self) -> u64 {
        self.claim_calls.load(Ordering::SeqCst)
    }

    /// How many seats `sub` holds now, ended leases included until a claim drops them (on `kid` only, when given).
    pub async fn seats_of(&self, sub: &str, kid: Option<&[u8]>) -> usize {
        self.seats.lock().await.get(sub).map_or(0, |held| {
            held.values()
                .filter(|h| kid.is_none_or(|k| h.kid == k))
                .count()
        })
    }

    /// How many address counts were made.
    pub fn address_calls(&self) -> u64 {
        self.address_calls.load(Ordering::SeqCst)
    }

    fn check(&self) -> Result<(), StoreError> {
        if self.down.load(Ordering::SeqCst) {
            Err(StoreError)
        } else {
            Ok(())
        }
    }
}

#[async_trait]
impl CredentialStore for MemoryStore {
    async fn lookup(&self, kid: &[u8]) -> Result<Lookup, StoreError> {
        self.check()?;
        *self.lookups.lock().await.entry(kid.to_vec()).or_default() += 1;
        Ok(Lookup {
            sealed: self.records.lock().await.get(kid).cloned(),
        })
    }

    async fn ping(&self) -> Result<(), StoreError> {
        self.check()
    }
}

#[async_trait]
impl ReplayStore for MemoryStore {
    async fn claim(
        &self,
        id: &[u8],
        _ttl: Duration,
        sub: &str,
        key: KeyHit<'_>,
    ) -> Result<Claim, StoreError> {
        self.check()?;
        self.claim_calls.fetch_add(1, Ordering::SeqCst);
        let mut hits = self.key_hits.lock().await;
        let n = hits
            .entry((sub.to_owned(), key.kid.to_vec(), key.window.index))
            .or_default();
        *n += 1;
        Ok(Claim {
            fresh: self.claims.lock().await.insert(id.to_vec()),
            sub_denied: self.denied_subs.lock().await.contains(sub),
            kid_denied: self
                .denied_person_kids
                .lock()
                .await
                .contains(&(sub.to_owned(), key.kid.to_vec())),
            key_hits: *n,
        })
    }

    async fn denied(&self, sub: &str, kid: &[u8]) -> Result<bool, StoreError> {
        self.check()?;
        Ok(self.denied_subs.lock().await.contains(sub)
            || self
                .denied_person_kids
                .lock()
                .await
                .contains(&(sub.to_owned(), kid.to_vec())))
    }

    async fn claim_connection(&self, t: TicketClaim<'_>) -> Result<Opened, StoreError> {
        self.check()?;
        self.claim_calls.fetch_add(1, Ordering::SeqCst);
        // one lock over the whole claim: two edges sharing this store race as two replicas race on Redis
        let mut seats = self.seats.lock().await;
        let mut claims = self.claims.lock().await;
        let (sub, kid) = (t.seat.sub, t.seat.kid);
        let key_hits = {
            let mut hits = self.key_hits.lock().await;
            let n = hits
                .entry((sub.to_owned(), kid.to_vec(), t.window.index))
                .or_default();
            *n += 1;
            *n
        };
        let claim = Claim {
            fresh: !claims.contains(t.id),
            sub_denied: self.denied_subs.lock().await.contains(sub),
            kid_denied: self
                .denied_person_kids
                .lock()
                .await
                .contains(&(sub.to_owned(), kid.to_vec())),
            key_hits,
        };
        let held = seats.entry(sub.to_owned()).or_default();
        held.retain(|_, h| h.until > t.lease.now);
        let on_key = held.values().filter(|h| h.kid == kid).count() as u64;
        let on_sub = held.len() as u64;
        let Caps {
            key_requests,
            key_connections,
            account_connections,
        } = t.caps;
        let admitted = claim.fresh
            && !claim.sub_denied
            && !claim.kid_denied
            && key_hits <= key_requests
            && on_key < key_connections
            && on_sub < account_connections;
        if admitted {
            claims.insert(t.id.to_vec());
            held.insert(
                t.seat.connection.to_vec(),
                Held {
                    kid: kid.to_vec(),
                    until: t.lease.until,
                },
            );
        }
        Ok(Opened {
            claim,
            key_connections: on_key,
            account_connections: on_sub,
            admitted,
        })
    }

    async fn renew_connection(&self, seat: Seat<'_>, lease: Lease) -> Result<bool, StoreError> {
        self.check()?;
        if let Some(h) = self
            .seats
            .lock()
            .await
            .get_mut(seat.sub)
            .and_then(|held| held.get_mut(seat.connection))
        {
            h.until = lease.until;
        }
        Ok(self.denied_subs.lock().await.contains(seat.sub)
            || self
                .denied_person_kids
                .lock()
                .await
                .contains(&(seat.sub.to_owned(), seat.kid.to_vec())))
    }

    async fn release_connection(&self, seat: Seat<'_>) -> Result<(), StoreError> {
        self.check()?;
        if let Some(held) = self.seats.lock().await.get_mut(seat.sub) {
            held.remove(seat.connection);
        }
        Ok(())
    }
}

#[async_trait]
impl RateStore for MemoryStore {
    async fn hit_address(&self, bucket: &str, window: Window) -> Result<u64, StoreError> {
        self.check()?;
        self.address_calls.fetch_add(1, Ordering::SeqCst);
        let mut hits = self.address_hits.lock().await;
        let n = hits.entry((bucket.to_owned(), window.index)).or_default();
        *n += 1;
        Ok(*n)
    }

    async fn hit_account(&self, sub: &str, route: &str, window: Window) -> Result<u64, StoreError> {
        self.check()?;
        let mut hits = self.account_hits.lock().await;
        let n = hits
            .entry((sub.to_owned(), route.to_owned(), window.index))
            .or_default();
        *n += 1;
        Ok(*n)
    }
}

/// What every [`CredentialStore`], [`ReplayStore`] and [`RateStore`] must do. `seed` puts a record and the two denials in place under the
/// adapter's own keys (the adapter's tests know how).
///
/// # Panics
/// When the adapter breaks the contract.
pub async fn conformance<S>(store: &S, seed: impl AsyncSeed)
where
    S: CredentialStore + ReplayStore + RateStore,
{
    store.ping().await.expect("ping");
    let kid = [7u8; 8];
    // nothing is known about an unseen kid, and the answer is not an error
    assert_eq!(store.lookup(&kid).await.expect("lookup"), Lookup::default());
    seed.record(&kid, b"sealed").await;
    let known = store.lookup(&kid).await.expect("lookup");
    assert_eq!(known.sealed.as_deref(), Some(&b"sealed"[..]));
    // a claim is made once
    let ttl = Duration::from_secs(30);
    let win = Window::at(1_800_000_000, 60);
    let hit = |kid: &'static [u8]| KeyHit { kid, window: win };
    let first = store
        .claim(b"c1", ttl, "alice", hit(b"k1"))
        .await
        .expect("claim");
    assert!(first.fresh && !first.sub_denied && !first.kid_denied);
    assert_eq!(first.key_hits, 1);
    let second = store
        .claim(b"c1", ttl, "alice", hit(b"k1"))
        .await
        .expect("claim");
    assert!(!second.fresh, "the second claim of one id is a replay");
    assert_eq!(
        second.key_hits, 2,
        "a key's requests are counted in a window"
    );
    let other = store
        .claim(b"c2", ttl, "alice", hit(b"k1"))
        .await
        .expect("claim");
    assert!(other.fresh, "another id is another claim");
    assert_eq!(other.key_hits, 3);
    assert_eq!(
        store
            .claim(b"c4", ttl, "alice", hit(b"k2"))
            .await
            .expect("claim")
            .key_hits,
        1,
        "another key has its own count"
    );
    let next = KeyHit {
        kid: b"k1",
        window: Window::at(1_800_000_060, 60),
    };
    assert_eq!(
        store
            .claim(b"c5", ttl, "alice", next)
            .await
            .expect("claim")
            .key_hits,
        1,
        "the next window starts again"
    );
    // an address is counted the same way
    for want in 1..=3 {
        assert_eq!(
            store.hit_address("203.0.113.9", win).await.expect("hit"),
            want
        );
    }
    assert_eq!(
        store.hit_address("203.0.113.10", win).await.expect("hit"),
        1
    );
    // a person on a route, apart from the same person on another route and from another person
    for want in 1..=3 {
        assert_eq!(
            store.hit_account("alice", "model", win).await.expect("hit"),
            want
        );
    }
    assert_eq!(
        store.hit_account("alice", "bff", win).await.expect("hit"),
        1
    );
    assert_eq!(
        store.hit_account("bob", "model", win).await.expect("hit"),
        1
    );
    // a denied person is said in the same call
    seed.deny_sub("bob").await;
    assert!(
        store
            .claim(b"c3", ttl, "bob", hit(b"k3"))
            .await
            .expect("claim")
            .sub_denied
    );
    // `denied` says the same without claiming anything
    assert!(store.denied("bob", b"k3").await.expect("denied"));
    assert!(!store.denied("alice", b"k8").await.expect("denied"));
    // a revoked key is said in the same call, for that person's key and no other
    seed.deny_kid("alice", b"k8").await;
    assert!(store.denied("alice", b"k8").await.expect("denied"));
    assert!(!store.denied("alice", b"k9").await.expect("denied"));
    let revoked = store
        .claim(b"c6", ttl, "alice", hit(b"k8"))
        .await
        .expect("claim");
    assert!(revoked.kid_denied && !revoked.sub_denied);
    assert!(
        !store
            .claim(b"c7", ttl, "alice", hit(b"k9"))
            .await
            .expect("claim")
            .kid_denied,
        "another key of the person is not revoked"
    );
    assert!(
        !store
            .claim(b"c8", ttl, "bob", hit(b"k8"))
            .await
            .expect("claim")
            .kid_denied,
        "the revocation is of that person's key"
    );
    connections(store).await;
}

fn ticket<'a>(
    id: &'a [u8],
    sub: &'a str,
    kid: &'a [u8],
    connection: &'a [u8],
    now: i64,
) -> TicketClaim<'a> {
    TicketClaim {
        id,
        ttl: Duration::from_secs(30),
        window: Window::at(now, 60),
        seat: Seat {
            sub,
            kid,
            connection,
        },
        lease: Lease {
            now,
            until: now + 90,
            secs: 90,
        },
        caps: Caps {
            key_requests: 600,
            key_connections: 2,
            account_connections: 3,
        },
    }
}

/// The WebSocket seats (ADR-0068, amended 2026-12-02): a ticket is claimed and its seat taken in one atomic call, both caps
/// hold, a refused ticket is not spent, a lease ends, a seat is given back, and a recheck reads both denials.
async fn connections<S: ReplayStore>(store: &S) {
    let now = 1_800_000_000;
    let open = |id: &'static [u8], sub: &'static str, kid: &'static [u8]| {
        store.claim_connection(ticket(id, sub, kid, id, now))
    };
    let first = open(b"t1", "dora", b"ka").await.expect("claim");
    assert!(first.admitted && first.claim.fresh);
    assert_eq!((first.key_connections, first.account_connections), (0, 0));
    assert!(open(b"t2", "dora", b"ka").await.expect("claim").admitted);
    // the key is full: the third is refused, and its ticket is not spent
    let full = open(b"t3", "dora", b"ka").await.expect("claim");
    assert!(!full.admitted && full.claim.fresh);
    assert_eq!(full.key_connections, 2);
    assert!(
        open(b"t3", "dora", b"ka").await.expect("claim").claim.fresh,
        "a refused ticket is not claimed"
    );
    // another key of the person has its own count, up to the person's cap of 3
    assert!(open(b"t4", "dora", b"kb").await.expect("claim").admitted);
    let account = open(b"t5", "dora", b"kb").await.expect("claim");
    assert!(!account.admitted);
    assert_eq!(
        (account.key_connections, account.account_connections),
        (1, 3)
    );
    // a ticket claimed once is a replay
    let again = open(b"t1", "dora", b"kb").await.expect("claim");
    assert!(!again.claim.fresh && !again.admitted);
    // a seat given back frees its place on the key and on the person
    let seat = |connection: &'static [u8], kid: &'static [u8]| Seat {
        sub: "dora",
        kid,
        connection,
    };
    store
        .release_connection(seat(b"t1", b"ka"))
        .await
        .expect("release");
    let freed = open(b"t3", "dora", b"ka").await.expect("claim");
    assert!(freed.admitted, "the released seat is free");
    assert_eq!((freed.key_connections, freed.account_connections), (1, 2));
    // a lease that ended frees its seat at the next claim; a renewed one holds
    let later = now + 100;
    let renewed = store
        .renew_connection(
            seat(b"t2", b"ka"),
            Lease {
                now: now + 50,
                until: later + 90,
                secs: 90,
            },
        )
        .await
        .expect("renew");
    assert!(!renewed, "nobody is denied");
    let after = store
        .claim_connection(ticket(b"t6", "dora", b"ka", b"t6", later))
        .await
        .expect("claim");
    assert!(after.admitted);
    assert_eq!(
        (after.key_connections, after.account_connections),
        (1, 1),
        "t3 and t4 ended, t2 was renewed"
    );
    // a seat that is gone is not taken again by a renewal
    store
        .renew_connection(
            seat(b"t4", b"kb"),
            Lease {
                now: later,
                until: later + 90,
                secs: 90,
            },
        )
        .await
        .expect("renew");
    let check = store
        .claim_connection(ticket(b"t7", "dora", b"kb", b"t7", later))
        .await
        .expect("claim");
    assert_eq!((check.key_connections, check.account_connections), (0, 2));
    // a denied person or key: refused, nothing written
    let denied = open(b"t8", "bob", b"kc").await.expect("claim");
    assert!(denied.claim.sub_denied && !denied.admitted);
    let revoked = open(b"t9", "alice", b"k8").await.expect("claim");
    assert!(revoked.claim.kid_denied && !revoked.admitted);
    // over the key's request limit: refused, nothing written
    let mut limited = ticket(b"t10", "erin", b"kd", b"t10", now);
    limited.caps.key_requests = 0;
    let limited = store.claim_connection(limited).await.expect("claim");
    assert!(limited.claim.fresh && !limited.admitted);
    assert!(
        store
            .claim_connection(ticket(b"t10", "erin", b"kd", b"t10", now))
            .await
            .expect("claim")
            .admitted,
        "and the ticket is still good"
    );
    // racing claims for one key take exactly the cap
    let racing: Vec<_> = (0..8u8)
        .map(|i| {
            let id = [b'r', i];
            async move {
                store
                    .claim_connection(ticket(&id, "frank", b"ke", &id, now))
                    .await
                    .expect("claim")
                    .admitted
            }
        })
        .collect();
    let admitted = futures_util::future::join_all(racing)
        .await
        .into_iter()
        .filter(|a| *a)
        .count();
    assert_eq!(
        admitted, 2,
        "eight racing claims take the two seats and no more"
    );
    // a recheck reads both denials, for that person's key and no other
    let renew = |sub: &'static str, kid: &'static [u8]| {
        store.renew_connection(
            Seat {
                sub,
                kid,
                connection: b"none",
            },
            Lease {
                now,
                until: now + 90,
                secs: 90,
            },
        )
    };
    assert!(
        renew("bob", b"k0").await.expect("renew"),
        "a blocked person"
    );
    assert!(renew("alice", b"k8").await.expect("renew"), "a revoked key");
    assert!(
        !renew("alice", b"k9").await.expect("renew"),
        "another key of the person"
    );
    assert!(
        !renew("carol", b"k8").await.expect("renew"),
        "another person's key"
    );
}

/// How a conformance run puts data where the adapter reads it.
#[async_trait]
pub trait AsyncSeed: Send + Sync {
    /// A sealed record under `kid`.
    async fn record(&self, kid: &[u8], sealed: &[u8]);
    /// `deny:{<sub>}:kid:<kid>`.
    async fn deny_kid(&self, sub: &str, kid: &[u8]);
    /// `deny:sub:<sub>`.
    async fn deny_sub(&self, sub: &str);
}

#[async_trait]
impl AsyncSeed for Arc<MemoryStore> {
    async fn record(&self, kid: &[u8], sealed: &[u8]) {
        self.put(kid, sealed).await;
    }

    async fn deny_kid(&self, sub: &str, kid: &[u8]) {
        MemoryStore::deny_kid(self, sub, kid).await;
    }

    async fn deny_sub(&self, sub: &str) {
        MemoryStore::deny_sub(self, sub).await;
    }
}
