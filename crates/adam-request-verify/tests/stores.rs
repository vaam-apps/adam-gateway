//! The two stores against their conformance suite: the in-memory fake always, and the Redis adapter against a real Redis
//! (`ANOTHER_TEST_REDIS_URL`, as the other services' tests; CI starts one). Without a Redis the adapter's test is skipped
//! unless `ANOTHER_TEST_REQUIRE_REDIS` is set, as CI does.

use std::time::Duration;

use adam_request_verify::ports::{
    Caps, CredentialStore, KeyHit, Lease, RateStore, ReplayStore, Seat, TicketClaim, Window,
};
use adam_request_verify::redis_store::RedisStore;
use adam_request_verify::testkit::{AsyncSeed, MemoryStore, conformance};
use async_trait::async_trait;

#[tokio::test]
async fn the_memory_store_conforms() {
    let store = MemoryStore::new();
    conformance(&*store, store.clone()).await;
}

struct RedisSeed(RedisStore);

impl RedisSeed {
    async fn set(&self, key: String, value: &[u8]) {
        let _: () = self
            .0
            .command(redis::cmd("SET").arg(key).arg(value))
            .await
            .unwrap();
    }
}

#[async_trait]
impl AsyncSeed for RedisSeed {
    async fn record(&self, kid: &[u8], sealed: &[u8]) {
        self.set(self.0.cert_key(kid), sealed).await;
    }

    async fn deny_kid(&self, sub: &str, kid: &[u8]) {
        self.set(self.0.deny_kid_key(sub, kid), b"1").await;
    }

    async fn deny_sub(&self, sub: &str) {
        self.set(self.0.deny_sub_key(sub), b"1").await;
    }
}

fn hit() -> KeyHit<'static> {
    KeyHit {
        kid: b"kid",
        window: Window::at(1_800_000_000, 60),
    }
}

fn ticket(now: i64) -> TicketClaim<'static> {
    TicketClaim {
        id: b"wsttl",
        ttl: Duration::from_secs(7),
        window: hit().window,
        seat: Seat {
            sub: "gina",
            kid: b"kid",
            connection: b"conn-1",
        },
        lease: Lease {
            now,
            until: now + 90,
            secs: 90,
        },
        caps: Caps {
            key_requests: 600,
            key_connections: 8,
            account_connections: 32,
        },
    }
}

fn url() -> String {
    std::env::var("ANOTHER_TEST_REDIS_URL").unwrap_or_else(|_| "redis://127.0.0.1:6379/".to_owned())
}

#[tokio::test]
async fn the_redis_store_conforms() {
    // a prefix of its own, so a run never meets another's keys
    let prefix = format!("edge-test-{}:", std::process::id());
    let Ok(store) =
        RedisStore::connect(&url(), &prefix, Duration::from_millis(500), None, false).await
    else {
        assert!(
            std::env::var("ANOTHER_TEST_REQUIRE_REDIS").is_err(),
            "ANOTHER_TEST_REQUIRE_REDIS is set and Redis does not answer at {}",
            url()
        );
        eprintln!("skipped: no Redis at {}", url());
        return;
    };
    conformance(&store, RedisSeed(store.clone())).await;
    // a claim lasts as long as it was asked to, and not longer
    store
        .claim(b"ttl", Duration::from_secs(7), "alice", hit())
        .await
        .unwrap();
    let ttl: i64 = store
        .command(redis::cmd("TTL").arg(store.replay_key(b"ttl", "alice")))
        .await
        .unwrap();
    assert!((1..=7).contains(&ttl), "the claim's TTL is {ttl}");
    // a counter dies with its window (twice its length), so no counter outlives its use
    let window = hit().window;
    store.hit_address("198.51.100.1", window).await.unwrap();
    for key in [
        store.key_rate_key("alice", b"kid", window),
        store.address_rate_key("198.51.100.1", window),
    ] {
        let ttl: i64 = store.command(redis::cmd("TTL").arg(&key)).await.unwrap();
        assert!((1..=120).contains(&ttl), "{key} has TTL {ttl}");
    }
    // a ticket's seat is one member, scored by its lease's end, in two sets of the person's slot that outlive no lease
    let now = 1_800_000_000;
    assert!(store.claim_connection(ticket(now)).await.unwrap().admitted);
    for key in [
        store.key_connections_key("gina", b"kid"),
        store.account_connections_key("gina"),
    ] {
        assert!(key.contains("{gina}"), "{key} is in the person's slot");
        let score: Option<i64> = store
            .command(redis::cmd("ZSCORE").arg(&key).arg(hex::encode(b"conn-1")))
            .await
            .unwrap();
        assert_eq!(score, Some(now + 90), "{key}");
        let ttl: i64 = store.command(redis::cmd("TTL").arg(&key)).await.unwrap();
        assert!((1..=180).contains(&ttl), "{key} has TTL {ttl}");
    }
    let ttl: i64 = store
        .command(redis::cmd("TTL").arg(store.replay_key(b"wsttl", "gina")))
        .await
        .unwrap();
    assert!((1..=7).contains(&ttl), "the ticket's claim has TTL {ttl}");
}

/// The same suite against a Redis cluster: set `ANOTHER_TEST_REDIS_CLUSTER_URL` to a seed node. CI's `local` services start
/// one and set it (`tools/ci/services.sh`); without it the test is skipped unless `ANOTHER_TEST_REQUIRE_REDIS_CLUSTER` is set.
#[tokio::test]
async fn the_redis_store_conforms_on_a_cluster() {
    let Ok(url) = std::env::var("ANOTHER_TEST_REDIS_CLUSTER_URL") else {
        assert!(
            std::env::var("ANOTHER_TEST_REQUIRE_REDIS_CLUSTER").is_err(),
            "a cluster is required and none is given"
        );
        eprintln!("skipped: no ANOTHER_TEST_REDIS_CLUSTER_URL");
        return;
    };
    let prefix = format!("edge-test-{}:", std::process::id());
    let store = RedisStore::connect(&url, &prefix, Duration::from_millis(500), None, true)
        .await
        .expect("the cluster answers");
    conformance(&store, RedisSeed(store.clone())).await;
}

#[tokio::test]
async fn a_store_that_is_gone_is_an_error_not_an_empty_answer() {
    // port 9 (discard) never answers a Redis
    assert!(
        RedisStore::connect(
            "redis://127.0.0.1:9/",
            "",
            Duration::from_millis(200),
            None,
            false
        )
        .await
        .is_err()
    );
    let store = MemoryStore::new();
    store.set_down(true);
    assert!(store.lookup(&[0; 8]).await.is_err());
    assert!(
        store
            .claim(b"x", Duration::from_secs(1), "a", hit())
            .await
            .is_err()
    );
    assert!(
        store
            .hit_address("203.0.113.9", hit().window)
            .await
            .is_err()
    );
    let t = ticket(1_800_000_000);
    assert!(store.claim_connection(t).await.is_err());
    assert!(store.renew_connection(t.seat, t.lease).await.is_err());
    assert!(store.release_connection(t.seat).await.is_err());
    assert!(store.ping().await.is_err());
}
