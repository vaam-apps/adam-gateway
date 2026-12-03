//! What the limits cost a request in Redis time (ADR-0068, amended 2026-11-30), measured against a real Redis. Manual: the
//! figures depend on the network, so CI does not assert them.
//!
//! ```sh
//! ANOTHER_TEST_REDIS_URL=redis://127.0.0.1:6379/ cargo test -p adam-request-verify --test limits_cost --release -- --ignored --nocapture
//! ```
//!
//! It signs 3,000 requests, then times `Verifier::admit` for each (the record lookup, the signature, the claim with the key's
//! count), once without the address count and once with it. The count is asked beside the lookup, so the second run should
//! cost about the same as the first, not one round trip more.

use std::net::IpAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use adam_request_verify::cose::Key;
use adam_request_verify::ports::{Clock, SystemClock};
use adam_request_verify::record::KeyRecord;
use adam_request_verify::redis_store::RedisStore;
use adam_request_verify::sign::{Signer, seal};
use adam_request_verify::verify::{Limits, Plan, Policy, ReqView, Verifier};
use ring::rand::SystemRandom;
use ring::signature::{Ed25519KeyPair, KeyPair};

const AUD: &str = "https://api.edge.test.invalid";
const N: usize = 3000;

fn pct(v: &mut [Duration], p: f64) -> Duration {
    v.sort();
    v[((v.len() as f64 * p) as usize).min(v.len() - 1)]
}

#[tokio::test]
#[ignore = "a measurement, not a check"]
async fn the_address_count_rides_beside_the_lookup() {
    let url = std::env::var("ANOTHER_TEST_REDIS_URL")
        .unwrap_or_else(|_| "redis://127.0.0.1:6379/".to_owned());
    let prefix = format!("edge-cost-{}:", std::process::id());
    let store = Arc::new(
        RedisStore::connect(&url, &prefix, Duration::from_millis(500), None, false)
            .await
            .expect("Redis answers"),
    );
    let rng = SystemRandom::new();
    let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
    let idp = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap();
    let seal_key = Key {
        ed25519: true,
        public: idp.public_key().as_ref().to_vec(),
    };
    let now = SystemClock.now();
    let signer = Signer::generate(true);
    let rec: KeyRecord = signer.record("alice", "dev-1", "phone", now - 1000, now + 100_000);
    let _: () = store
        .command(redis::cmd("SET").arg(store.cert_key(&signer.kid)).arg(seal(
            &idp,
            &signer.kid,
            &rec,
        )))
        .await
        .unwrap();
    let limits = Limits {
        key_requests: u64::MAX,
        address_requests: u64::MAX,
        ..Limits::default()
    };
    let verifier = Verifier::new(
        store.clone(),
        store.clone(),
        store.clone(),
        Arc::new(SystemClock),
        seal_key,
        limits,
    );
    let policy = Policy {
        audience: AUD,
        max_body: 1 << 20,
        max_stream: 64 << 20,
    };
    let addr: IpAddr = "198.51.100.7".parse().unwrap();
    for (label, addr) in [
        ("warm-up", None),
        ("key count only", None),
        ("key and address count", Some(addr)),
    ] {
        let sigs: Vec<String> = (0..N)
            .map(|_| signer.request_signature(AUD, "GET", "/api/me", None, b"", SystemClock.now()))
            .collect();
        let mut times = Vec::with_capacity(N);
        for sig in &sigs {
            let view = ReqView {
                addr,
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
        eprintln!(
            "{label:>24}: p50 {:>7.1?}  p99 {:>7.1?}  ({N} requests)",
            pct(&mut times, 0.5),
            pct(&mut times, 0.99)
        );
    }
}
