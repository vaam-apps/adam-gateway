//! The Redis adapter of the in-flight cap (ADR-AG-0004): a lease set per person in the Redis of the rate limits. It takes
//! slots up to the cap and no further, gives one back, renews a live one, lets a leaked one end with its lease, keeps
//! persons apart, holds the cap when many takes race, and a call through the gateway gives its slot back (`in_flight.rs`
//! covers a store that stops answering). As the other
//! Redis tests of the repository, it uses `ANOTHER_TEST_REDIS_URL` (and `ANOTHER_TEST_REDIS_CLUSTER_URL` for a cluster);
//! without a server it is skipped, and fails when `ANOTHER_TEST_REQUIRE_REDIS` is set (CI sets it).
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "common.rs"]
mod common;

use std::sync::Arc;
use std::time::Duration;

use adam_gateway::in_flight::{InFlight, InFlightStore, RedisInFlight};
use adam_request_verify::ports::{Lease, SystemClock};
use adam_request_verify::redis_store::RedisStore;
use common::{Options, start};
use serde_json::json;

const NOW: i64 = 1_900_000_050;

fn prefix() -> String {
    format!(
        "gwtest-inflight-{}-{}:",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    )
}

/// The server, or `None` (skipped) when there is none and nothing requires one.
async fn connect(url: &str, prefix: &str, cluster: bool) -> Option<RedisStore> {
    match RedisStore::connect(url, prefix, Duration::from_millis(500), None, cluster).await {
        Ok(store) => Some(store),
        Err(_) => {
            assert!(
                std::env::var("ANOTHER_TEST_REQUIRE_REDIS").is_err(),
                "ANOTHER_TEST_REQUIRE_REDIS is set and Redis does not answer at {url}"
            );
            eprintln!("skipped: no Redis at {url}");
            None
        }
    }
}

fn lease(now: i64, secs: u64) -> Lease {
    Lease {
        now,
        until: now + i64::try_from(secs).unwrap(),
        secs,
    }
}

async fn suite(redis: RedisStore, prefix: String) {
    let store = RedisInFlight::new(redis.clone(), prefix.clone());
    let key = store.key("acc_a");
    assert_eq!(key, format!("{prefix}inflight:{{acc_a}}"));

    // Up to the cap, and not past it.
    assert!(store.take("acc_a", "s1", lease(NOW, 60), 2).await.unwrap());
    assert!(store.take("acc_a", "s2", lease(NOW, 60), 2).await.unwrap());
    assert!(!store.take("acc_a", "s3", lease(NOW, 60), 2).await.unwrap());
    assert_eq!(redis.leases_held(&key, NOW).await.unwrap(), 2);
    // Another person has a set of their own.
    assert!(store.take("acc_b", "s1", lease(NOW, 60), 2).await.unwrap());

    // A slot given back is free at once.
    store.release("acc_a", "s1").await.unwrap();
    assert!(store.take("acc_a", "s3", lease(NOW, 60), 2).await.unwrap());
    assert!(!store.take("acc_a", "s4", lease(NOW, 60), 2).await.unwrap());

    // A renewed slot outlives its first lease; one that is not renewed ends with it, and a take drops it.
    store
        .renew("acc_a", "s2", lease(NOW + 30, 60))
        .await
        .unwrap();
    assert_eq!(
        redis.leases_held(&key, NOW + 60).await.unwrap(),
        1,
        "s3 ended, s2 renewed"
    );
    assert!(
        store
            .take("acc_a", "s5", lease(NOW + 60, 60), 2)
            .await
            .unwrap()
    );
    assert!(
        !store
            .take("acc_a", "s6", lease(NOW + 60, 60), 2)
            .await
            .unwrap()
    );
    // A slot whose lease ended is not brought back by a renewal.
    store
        .renew("acc_a", "s3", lease(NOW + 61, 60))
        .await
        .unwrap();
    assert_eq!(redis.leases_held(&key, NOW + 61).await.unwrap(), 2);

    // The set lives twice a lease after its last write, so a person who stops calling leaves nothing behind.
    let ttl = redis.ttl(&key).await.unwrap();
    assert!((1..=120).contains(&ttl), "{ttl}");

    // Many takes that race hold the cap.
    let racing = RedisInFlight::new(redis.clone(), prefix.clone());
    let racing = Arc::new(racing);
    let mut tasks = Vec::new();
    for i in 0..20 {
        let racing = Arc::clone(&racing);
        tasks.push(tokio::spawn(async move {
            racing
                .take("acc_race", &format!("r{i}"), lease(NOW, 60), 4)
                .await
                .unwrap()
        }));
    }
    let mut taken = 0;
    for task in tasks {
        if task.await.unwrap() {
            taken += 1;
        }
    }
    assert_eq!(taken, 4);

    for account in ["acc_a", "acc_b", "acc_race"] {
        redis.delete(&store.key(account)).await.unwrap();
    }
}

#[tokio::test]
async fn the_redis_adapter_on_one_node() {
    let url = std::env::var("ANOTHER_TEST_REDIS_URL")
        .unwrap_or_else(|_| "redis://127.0.0.1:6379/".to_owned());
    let prefix = prefix();
    if let Some(redis) = connect(&url, &prefix, false).await {
        suite(redis, prefix).await;
    }
}

#[tokio::test]
async fn the_redis_adapter_on_a_cluster() {
    let Ok(url) = std::env::var("ANOTHER_TEST_REDIS_CLUSTER_URL") else {
        assert!(
            std::env::var("ANOTHER_TEST_REQUIRE_REDIS").is_err(),
            "ANOTHER_TEST_REQUIRE_REDIS is set and ANOTHER_TEST_REDIS_CLUSTER_URL is not"
        );
        eprintln!("skipped: ANOTHER_TEST_REDIS_CLUSTER_URL is not set");
        return;
    };
    let prefix = prefix();
    if let Some(redis) = connect(&url, &prefix, true).await {
        suite(redis, prefix).await;
    }
}

#[tokio::test]
async fn through_the_gateway_a_finished_call_gives_its_slot_back() {
    let url = std::env::var("ANOTHER_TEST_REDIS_URL")
        .unwrap_or_else(|_| "redis://127.0.0.1:6379/".to_owned());
    let prefix = prefix();
    let Some(redis) = connect(&url, &prefix, false).await else {
        return;
    };
    let store = RedisInFlight::new(redis.clone(), prefix.clone());
    let key = store.key("acc_test");
    let harness = start(Options {
        in_flight: Some(InFlight::new(1, Arc::new(store), Arc::new(SystemClock))),
        ..Options::default()
    })
    .await;
    let call = || {
        harness
            .post(
                "/openai/v1/responses",
                &json!({"model": "m-json", "input": "hi"}),
            )
            .send()
    };
    for _ in 0..3 {
        assert_eq!(call().await.unwrap().status(), 200);
        let now = i64::try_from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs(),
        )
        .unwrap();
        let mut held = 1;
        for _ in 0..200 {
            held = redis.leases_held(&key, now).await.unwrap();
            if held == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(held, 0, "the slot is given back");
    }
}
