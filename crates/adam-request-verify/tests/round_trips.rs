//! Redis round trips and time of one decision, measured against a real Redis (ADR-0068, amended 2026-12-01). Manual: the
//! figures depend on the network, so CI does not assert them.
//!
//! ```sh
//! ANOTHER_TEST_REDIS_URL=redis://127.0.0.1:6379/ cargo test -p adam-request-verify --test round_trips --release -- --ignored --nocapture
//! ANOTHER_TEST_REDIS_CLUSTER_URL=redis://127.0.0.1:7001/ cargo test -p adam-request-verify --test round_trips --release -- --ignored --nocapture
//! ```
//!
//! It wraps the Redis store in a counter, signs 3,000 requests of one key, and times `Verifier::admit` for each, with the
//! per-address count on. It prints the sequential round trips a request made (the record lookup and the claim; the address
//! count runs beside them and is counted apart), and the p50 and p99 of the decision.

use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use adam_request_verify::cose::Key;
use adam_request_verify::error::StoreError;
use adam_request_verify::ports::{
    Claim, Clock, CredentialStore, KeyHit, Lease, Lookup, Opened, RateStore, ReplayStore, Seat,
    SystemClock, TicketClaim, Window,
};
use adam_request_verify::redis_store::RedisStore;
use adam_request_verify::sign::{Signer, seal};
use adam_request_verify::verify::{Limits, Plan, Policy, ReqView, Verifier};
use async_trait::async_trait;
use ring::rand::SystemRandom;
use ring::signature::{Ed25519KeyPair, KeyPair};

const AUD: &str = "https://api.edge.test.invalid";
const N: usize = 3000;

struct Counting {
    inner: RedisStore,
    lookups: AtomicU64,
    claims: AtomicU64,
    addresses: AtomicU64,
}

#[async_trait]
impl CredentialStore for Counting {
    async fn lookup(&self, kid: &[u8]) -> Result<Lookup, StoreError> {
        self.lookups.fetch_add(1, Ordering::SeqCst);
        self.inner.lookup(kid).await
    }
    async fn ping(&self) -> Result<(), StoreError> {
        self.inner.ping().await
    }
}

#[async_trait]
impl ReplayStore for Counting {
    async fn claim(
        &self,
        id: &[u8],
        ttl: Duration,
        sub: &str,
        key: KeyHit<'_>,
    ) -> Result<Claim, StoreError> {
        self.claims.fetch_add(1, Ordering::SeqCst);
        self.inner.claim(id, ttl, sub, key).await
    }
    async fn denied(&self, sub: &str, kid: &[u8]) -> Result<bool, StoreError> {
        self.inner.denied(sub, kid).await
    }
    async fn claim_connection(&self, ticket: TicketClaim<'_>) -> Result<Opened, StoreError> {
        self.claims.fetch_add(1, Ordering::SeqCst);
        self.inner.claim_connection(ticket).await
    }
    async fn renew_connection(&self, seat: Seat<'_>, lease: Lease) -> Result<bool, StoreError> {
        self.inner.renew_connection(seat, lease).await
    }
    async fn release_connection(&self, seat: Seat<'_>) -> Result<(), StoreError> {
        self.inner.release_connection(seat).await
    }
}

#[async_trait]
impl RateStore for Counting {
    async fn hit_address(&self, bucket: &str, window: Window) -> Result<u64, StoreError> {
        self.addresses.fetch_add(1, Ordering::SeqCst);
        self.inner.hit_address(bucket, window).await
    }
    async fn hit_account(&self, sub: &str, route: &str, window: Window) -> Result<u64, StoreError> {
        self.inner.hit_account(sub, route, window).await
    }
}

fn pct(v: &mut [Duration], p: f64) -> Duration {
    v.sort();
    v[((v.len() as f64 * p) as usize).min(v.len() - 1)]
}

#[tokio::test]
#[ignore = "a measurement, not a check"]
async fn round_trips_and_time_of_one_decision() {
    let (url, cluster) = match std::env::var("ANOTHER_TEST_REDIS_CLUSTER_URL") {
        Ok(u) => (u, true),
        Err(_) => (
            std::env::var("ANOTHER_TEST_REDIS_URL")
                .unwrap_or_else(|_| "redis://127.0.0.1:6379/".to_owned()),
            false,
        ),
    };
    let prefix = format!("edge-rt-{}:", std::process::id());
    let inner = RedisStore::connect(&url, &prefix, Duration::from_millis(500), None, cluster)
        .await
        .expect("Redis answers");
    let rng = SystemRandom::new();
    let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
    let idp = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap();
    let seal_key = Key {
        ed25519: true,
        public: idp.public_key().as_ref().to_vec(),
    };
    let now = SystemClock.now();
    let signer = Signer::generate(true);
    let rec = signer.record("alice", "dev-1", "phone", now - 1000, now + 100_000);
    let _: () = inner
        .command(redis::cmd("SET").arg(inner.cert_key(&signer.kid)).arg(seal(
            &idp,
            &signer.kid,
            &rec,
        )))
        .await
        .unwrap();
    let store = Arc::new(Counting {
        inner,
        lookups: AtomicU64::new(0),
        claims: AtomicU64::new(0),
        addresses: AtomicU64::new(0),
    });
    let verifier = Verifier::new(
        store.clone(),
        store.clone(),
        store.clone(),
        Arc::new(SystemClock),
        seal_key,
        Limits {
            key_requests: u64::MAX,
            address_requests: u64::MAX,
            ..Limits::default()
        },
    );
    let policy = Policy {
        audience: AUD,
        max_body: 1 << 20,
        max_stream: 64 << 20,
    };
    let addr: IpAddr = "198.51.100.7".parse().unwrap();
    for label in ["warm-up", "steady"] {
        let sigs: Vec<String> = (0..N)
            .map(|_| signer.request_signature(AUD, "GET", "/api/me", None, b"", SystemClock.now()))
            .collect();
        let before = (
            store.lookups.load(Ordering::SeqCst),
            store.claims.load(Ordering::SeqCst),
            store.addresses.load(Ordering::SeqCst),
        );
        let mut times = Vec::with_capacity(N);
        for sig in &sigs {
            let view = ReqView {
                addr: Some(addr),
                method: "GET",
                path: "/api/me",
                query: None,
                request_signature: Some(sig),
                stream_header: None,
                content_type: None,
                has_body: false,
                content_length: None,
            };
            let t = Instant::now();
            let plan = verifier.admit(&view, &policy).await;
            times.push(t.elapsed());
            assert!(matches!(plan, Ok(Plan::Done(_))));
        }
        let (l, c, a) = (
            store.lookups.load(Ordering::SeqCst) - before.0,
            store.claims.load(Ordering::SeqCst) - before.1,
            store.addresses.load(Ordering::SeqCst) - before.2,
        );
        eprintln!(
            "{label:>8} ({}): sequential round trips per request {:.3} (lookups {l}, claims {c}), address counts {a}, p50 {:>7.1?}  p99 {:>7.1?}  ({N} requests)",
            if cluster { "cluster" } else { "single" },
            (l + c) as f64 / N as f64,
            pct(&mut times, 0.5),
            pct(&mut times, 0.99)
        );
    }
}
