//! The record cache (ADR-0068, amended 2026-12-01): a hit makes one Redis round trip and a miss two, a hit gives the verdict a
//! miss gives, a revocation acts at once, a forged signature writes nothing, and a changed list of seal keys starts empty.

use std::sync::Arc;

use adam_request_verify::cose::Key;
use adam_request_verify::error::Reason;
use adam_request_verify::record::KeyRecord;
use adam_request_verify::sign::{Signer, seal};
use adam_request_verify::testkit::{FixedClock, MemoryStore};
use adam_request_verify::verify::{Limits, Plan, Policy, ReqView, Verifier};
use ring::rand::SystemRandom;
use ring::signature::{Ed25519KeyPair, KeyPair};

const AUD: &str = "https://api.edge.test.invalid";
const NOW: i64 = 1_800_000_000;

struct Idp {
    pair: Ed25519KeyPair,
}

impl Idp {
    fn new() -> Self {
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).unwrap();
        Self {
            pair: Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap(),
        }
    }
    fn key(&self) -> Key {
        Key {
            ed25519: true,
            public: self.pair.public_key().as_ref().to_vec(),
        }
    }
}

fn limits(cache: usize) -> Limits {
    Limits {
        key_requests: u64::MAX,
        record_cache_entries: cache,
        ..Limits::default()
    }
}

fn verifier_at(
    store: &Arc<MemoryStore>,
    first: Key,
    lim: Limits,
    clock: Arc<FixedClock>,
) -> Verifier {
    Verifier::new(
        store.clone(),
        store.clone(),
        store.clone(),
        clock,
        first,
        lim,
    )
}

fn verifier(store: &Arc<MemoryStore>, first: Key, cache: usize) -> Verifier {
    verifier_at(store, first, limits(cache), FixedClock::at(NOW))
}

/// The sequential Redis round trips so far: the record lookup and the claim. The per-address count runs beside them.
fn round_trips(store: &MemoryStore, lookups: u64) -> u64 {
    lookups + store.claim_calls()
}

async fn admit(v: &Verifier, signer: &Signer) -> Result<(), Reason> {
    admit_at(v, signer, NOW).await
}

async fn admit_at(v: &Verifier, signer: &Signer, iat: i64) -> Result<(), Reason> {
    let sig = signer.request_signature(AUD, "GET", "/api/me", None, b"", iat);
    let view = ReqView {
        method: "GET",
        addr: None,
        path: "/api/me",
        query: None,
        request_signature: Some(&sig),
        stream_header: None,
        content_type: None,
        has_body: false,
        content_length: None,
    };
    let policy = Policy {
        audience: AUD,
        max_body: 1 << 20,
        max_stream: 1 << 20,
    };
    match v.admit(&view, &policy).await {
        Ok(Plan::Done(_)) => Ok(()),
        Ok(_) => panic!("a bodiless GET is decided on the headers"),
        Err(r) => Err(r),
    }
}

async fn put(store: &MemoryStore, idp: &Idp, signer: &Signer, rec: &KeyRecord) {
    store
        .put(&signer.kid, &seal(&idp.pair, &signer.kid, rec))
        .await;
}

#[tokio::test]
async fn a_hit_gives_the_verdict_a_miss_gives() {
    let idp = Idp::new();
    for (label, from, to, ok) in [
        ("valid", NOW - 10, NOW + 1000, true),
        ("expired", NOW - 1000, NOW - 10, false),
        ("not yet valid", NOW + 10, NOW + 1000, false),
    ] {
        let signer = Signer::generate(true);
        let store = MemoryStore::new();
        put(
            &store,
            &idp,
            &signer,
            &signer.record("a", "d", "phone", from, to),
        )
        .await;
        let cached = verifier(&store, idp.key(), 100);
        let uncached = verifier(&store, idp.key(), 0);
        for round in 0..3 {
            let (c, u) = (
                admit(&cached, &signer).await,
                admit(&uncached, &signer).await,
            );
            assert_eq!(c, u, "{label}, round {round}");
            assert_eq!(c.is_ok(), ok, "{label}, round {round}");
        }
        assert_eq!(uncached.opened_records(), 0);
        assert_eq!(cached.opened_records(), 1, "{label}: opened once, kept");
    }
}

#[tokio::test]
async fn a_hit_makes_one_round_trip_and_a_miss_two() {
    let idp = Idp::new();
    let signer = Signer::generate(true);
    let store = MemoryStore::new();
    let v = verifier(&store, idp.key(), 100);
    put(
        &store,
        &idp,
        &signer,
        &signer.record("alice", "d", "phone", NOW - 10, NOW + 1000),
    )
    .await;
    // a miss: the record, then the claim
    assert_eq!(admit(&v, &signer).await, Ok(()));
    assert_eq!(
        (store.lookups_total().await, store.claim_calls()),
        (1, 1),
        "a miss asks twice"
    );
    // every hit after it: the claim alone
    for n in 1..=5 {
        assert_eq!(admit(&v, &signer).await, Ok(()));
        let looked = store.lookups_total().await;
        assert_eq!(looked, 1, "a hit does not read the record again");
        assert_eq!(store.claim_calls(), 1 + n);
        assert_eq!(round_trips(&store, looked), 1 + 1 + n, "one a request");
    }
    // a verifier with the cache off asks twice every time
    let off = verifier(&store, idp.key(), 0);
    let (l0, c0) = (store.lookups_total().await, store.claim_calls());
    for _ in 0..3 {
        assert_eq!(admit(&off, &signer).await, Ok(()));
    }
    assert_eq!(
        (store.lookups_total().await - l0, store.claim_calls() - c0),
        (3, 3)
    );
}

#[tokio::test]
async fn a_record_that_changed_is_served_as_it_was_until_the_ttl() {
    let idp = Idp::new();
    let signer = Signer::generate(true);
    let store = MemoryStore::new();
    let clock = FixedClock::at(NOW);
    let lim = Limits {
        record_cache_secs: 60,
        ..limits(100)
    };
    let v = verifier_at(&store, idp.key(), lim, clock.clone());
    put(
        &store,
        &idp,
        &signer,
        &signer.record("a", "d", "phone", NOW - 10, NOW + 1000),
    )
    .await;
    assert_eq!(admit(&v, &signer).await, Ok(()));
    // the accepted risk: the identity provider's record is replaced by one that has expired, and this pod does not see it yet
    put(
        &store,
        &idp,
        &signer,
        &signer.record("a", "d", "phone", NOW - 100, NOW - 50),
    )
    .await;
    clock.set(NOW + 59);
    assert_eq!(
        admit_at(&v, &signer, NOW + 59).await,
        Ok(()),
        "within the TTL"
    );
    // at the TTL the record is read again, and the new one acts
    clock.set(NOW + 60);
    assert_eq!(admit_at(&v, &signer, NOW + 60).await, Err(Reason::Expired));
    assert_eq!(v.opened_records(), 1, "the new record is kept");
    // a flipped bit fails the seal on the next miss
    let mut sealed = seal(
        &idp.pair,
        &signer.kid,
        &signer.record("a", "d", "phone", NOW - 10, NOW + 1000),
    );
    let last = sealed.len() - 1;
    sealed[last] ^= 1;
    store.put(&signer.kid, &sealed).await;
    clock.set(NOW + 130);
    assert_eq!(
        admit_at(&v, &signer, NOW + 130).await,
        Err(Reason::UnknownKey)
    );
}

#[tokio::test]
async fn a_record_sealed_for_one_kid_is_not_served_for_another() {
    let idp = Idp::new();
    let (a, b) = (Signer::generate(true), Signer::generate(true));
    let store = MemoryStore::new();
    let v = verifier(&store, idp.key(), 100);
    put(
        &store,
        &idp,
        &a,
        &a.record("a", "d", "phone", NOW - 10, NOW + 1000),
    )
    .await;
    assert_eq!(admit(&v, &a).await, Ok(()));
    // Redis answers b's kid with a's sealed bytes: the seal binds the kid, so it fails, cache or not
    store
        .put(
            &b.kid,
            &seal(
                &idp.pair,
                &a.kid,
                &a.record("a", "d", "phone", NOW - 10, NOW + 1000),
            ),
        )
        .await;
    assert_eq!(admit(&v, &b).await, Err(Reason::UnknownKey));
}

#[tokio::test]
async fn a_revoked_kid_is_refused_on_a_hit_and_on_a_miss() {
    let idp = Idp::new();
    let signer = Signer::generate(true);
    let store = MemoryStore::new();
    let v = verifier(&store, idp.key(), 100);
    put(
        &store,
        &idp,
        &signer,
        &signer.record("alice", "d", "phone", NOW - 10, NOW + 1000),
    )
    .await;
    assert_eq!(admit(&v, &signer).await, Ok(()));
    assert_eq!(v.opened_records(), 1);
    // a hit: the record is not read, the key's denial is
    store.deny_kid("alice", &signer.kid).await;
    let looked = store.lookups_total().await;
    assert_eq!(admit(&v, &signer).await, Err(Reason::Revoked));
    assert_eq!(store.lookups_total().await, looked, "it was a hit");
    // a miss (a pod that has not seen the key) refuses it too
    let fresh = verifier(&store, idp.key(), 100);
    assert_eq!(admit(&fresh, &signer).await, Err(Reason::Revoked));
}

#[tokio::test]
async fn another_persons_denial_of_the_same_kid_does_not_refuse() {
    let idp = Idp::new();
    let signer = Signer::generate(true);
    let store = MemoryStore::new();
    let v = verifier(&store, idp.key(), 100);
    put(
        &store,
        &idp,
        &signer,
        &signer.record("alice", "d", "phone", NOW - 10, NOW + 1000),
    )
    .await;
    assert_eq!(admit(&v, &signer).await, Ok(()));
    store.deny_kid("mallory", &signer.kid).await;
    assert_eq!(admit(&v, &signer).await, Ok(()));
}

#[tokio::test]
async fn a_revoked_person_is_refused_on_a_hit() {
    let idp = Idp::new();
    let signer = Signer::generate(true);
    let store = MemoryStore::new();
    let v = verifier(&store, idp.key(), 100);
    put(
        &store,
        &idp,
        &signer,
        &signer.record("alice", "d", "phone", NOW - 10, NOW + 1000),
    )
    .await;
    assert_eq!(admit(&v, &signer).await, Ok(()));
    store.deny_sub("alice").await;
    let looked = store.lookups_total().await;
    assert_eq!(admit(&v, &signer).await, Err(Reason::Revoked));
    assert_eq!(store.lookups_total().await, looked, "it was a hit");
}

#[tokio::test]
async fn a_forged_signature_on_a_hit_writes_nothing() {
    let idp = Idp::new();
    let signer = Signer::generate(true);
    let store = MemoryStore::new();
    let v = verifier(&store, idp.key(), 100);
    put(
        &store,
        &idp,
        &signer,
        &signer.record("alice", "d", "phone", NOW - 10, NOW + 1000),
    )
    .await;
    assert_eq!(admit(&v, &signer).await, Ok(()));
    let (claims, lookups) = (store.claim_calls(), store.lookups_total().await);
    // the forger signs with their own key but names alice's kid
    let pkcs8 = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).unwrap();
    let forged = Signer::from_pkcs8(true, pkcs8.as_ref(), signer.kid);
    let sig = forged.request_signature(AUD, "GET", "/api/me", None, b"", NOW);
    let view = ReqView {
        method: "GET",
        addr: None,
        path: "/api/me",
        query: None,
        request_signature: Some(&sig),
        stream_header: None,
        content_type: None,
        has_body: false,
        content_length: None,
    };
    let policy = Policy {
        audience: AUD,
        max_body: 1 << 20,
        max_stream: 1 << 20,
    };
    let refused = v.admit(&view, &policy).await;
    assert!(matches!(refused, Err(Reason::BadSignature)), "refused");
    assert_eq!(store.claim_calls(), claims, "no claim, no rate count");
    assert_eq!(store.lookups_total().await, lookups, "and no read");
}

#[tokio::test]
async fn a_replay_is_refused_on_a_hit() {
    let idp = Idp::new();
    let signer = Signer::generate(true);
    let store = MemoryStore::new();
    let v = verifier(&store, idp.key(), 100);
    put(
        &store,
        &idp,
        &signer,
        &signer.record("alice", "d", "phone", NOW - 10, NOW + 1000),
    )
    .await;
    let sig = signer.request_signature(AUD, "GET", "/api/me", None, b"", NOW);
    let view = ReqView {
        method: "GET",
        addr: None,
        path: "/api/me",
        query: None,
        request_signature: Some(&sig),
        stream_header: None,
        content_type: None,
        has_body: false,
        content_length: None,
    };
    let policy = Policy {
        audience: AUD,
        max_body: 1 << 20,
        max_stream: 1 << 20,
    };
    // the first request is a miss and claims the nonce
    assert!(matches!(v.admit(&view, &policy).await, Ok(Plan::Done(_))));
    // the same signature again is a hit, and the claim says it was made
    let looked = store.lookups_total().await;
    assert!(matches!(
        v.admit(&view, &policy).await,
        Err(Reason::Replayed)
    ));
    assert_eq!(store.lookups_total().await, looked, "it was a hit");
}

#[tokio::test]
async fn the_cache_is_bounded_and_a_flood_of_unknown_kids_does_not_fill_it() {
    let idp = Idp::new();
    let store = MemoryStore::new();
    let v = verifier(&store, idp.key(), 16); // one entry a shard
    for _ in 0..200 {
        let s = Signer::generate(true);
        put(
            &store,
            &idp,
            &s,
            &s.record("a", "d", "phone", NOW - 10, NOW + 1000),
        )
        .await;
        assert_eq!(admit(&v, &s).await, Ok(()));
    }
    assert!(v.opened_records() <= 16, "{}", v.opened_records());
    for _ in 0..200 {
        let unknown = Signer::generate(true);
        assert_eq!(admit(&v, &unknown).await, Err(Reason::UnknownKey));
    }
    assert!(v.opened_records() <= 16);
}

#[tokio::test]
async fn an_unknown_kid_is_refused_beside_a_cached_one() {
    let idp = Idp::new();
    let (signer, other) = (Signer::generate(true), Signer::generate(true));
    let store = MemoryStore::new();
    let v = verifier(&store, idp.key(), 100);
    put(
        &store,
        &idp,
        &signer,
        &signer.record("a", "d", "phone", NOW - 10, NOW + 1000),
    )
    .await;
    assert_eq!(admit(&v, &signer).await, Ok(()));
    // a kid Redis does not know is refused, and the cached record of another kid does not help it
    assert_eq!(admit(&v, &other).await, Err(Reason::UnknownKey));
}

#[tokio::test]
async fn a_record_sealed_by_a_removed_key_is_refused_by_the_verifier_that_lacks_the_key() {
    let (old, new) = (Idp::new(), Idp::new());
    let signer = Signer::generate(true);
    let store = MemoryStore::new();
    put(
        &store,
        &old,
        &signer,
        &signer.record("a", "d", "phone", NOW - 10, NOW + 1000),
    )
    .await;
    // rotation under way: the edge trusts both keys, and caches the record the old key sealed
    let rotating = verifier(&store, new.key(), 100).with_extra_seal_keys(vec![old.key()]);
    assert_eq!(admit(&rotating, &signer).await, Ok(()));
    assert_eq!(rotating.opened_records(), 1);
    // the old key is removed from `seal.publicKeysHex`, and the edge restarts: a new verifier, an empty cache
    let rotated = verifier(&store, new.key(), 100);
    assert_eq!(rotated.opened_records(), 0);
    assert_eq!(admit(&rotated, &signer).await, Err(Reason::UnknownKey));
}

#[tokio::test]
async fn a_clone_that_changes_the_seal_keys_does_not_share_the_cache() {
    let (a, b) = (Idp::new(), Idp::new());
    let signer = Signer::generate(true);
    let store = MemoryStore::new();
    put(
        &store,
        &b,
        &signer,
        &signer.record("a", "d", "phone", NOW - 10, NOW + 1000),
    )
    .await;
    let wider = verifier(&store, a.key(), 100).with_extra_seal_keys(vec![b.key()]);
    assert_eq!(admit(&wider, &signer).await, Ok(()));
    let narrower = verifier(&store, a.key(), 100);
    assert_eq!(admit(&narrower, &signer).await, Err(Reason::UnknownKey));
    // a clone that adds keys starts empty and leaves the original alone
    let cloned = narrower.clone().with_extra_seal_keys(vec![b.key()]);
    assert_eq!(cloned.opened_records(), 0);
    assert_eq!(admit(&cloned, &signer).await, Ok(()));
    assert_eq!(narrower.opened_records(), 0);
    assert_eq!(admit(&narrower, &signer).await, Err(Reason::UnknownKey));
}
