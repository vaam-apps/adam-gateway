//! The cap on a provider's calls in flight (`providers[].maxConcurrent`, ADR-AG-NNNN, proposed): the call past the cap is a
//! 429 `model_busy` with `Retry-After` that reaches neither the provider nor adam-treasury; a call that ends, however it ends,
//! gives its slot back; a person's own cap (`too_many_in_flight`) stays a different answer; and two gateways that share one
//! Redis share the count. The slots are the in-memory testkit store with a fixed clock; the shared-Redis test uses
//! `ANOTHER_TEST_REDIS_URL` (default `redis://127.0.0.1:6379/`) and is skipped without a server, and fails when
//! `ANOTHER_TEST_REQUIRE_REDIS` is set (CI sets it).
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "common.rs"]
mod common;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use adam_gateway::in_flight::{InFlight, InFlightStore, ProviderCap, RedisInFlight};
use adam_gateway::redis_store::RedisStore;
use adam_gateway::testkit::MemoryInFlight;
use adam_request_verify::testkit::FixedClock;
use common::{Harness, Options, start};
use serde_json::{Value, json};

const NOW: i64 = 1_900_000_050;
const OPENAI: &str = "/openai/v1/responses";

/// A gateway whose provider `stub` runs `max` calls at once, its slots in the returned store.
async fn gateway(max: u64, retry_after: u64, options: Options) -> (Harness, Arc<MemoryInFlight>) {
    let store = MemoryInFlight::new();
    let cap = ProviderCap::new(
        "stub".to_owned(),
        max,
        retry_after,
        store.clone(),
        FixedClock::at(NOW),
    );
    let harness = start(Options {
        provider_caps: HashMap::from([("stub".to_owned(), cap)]),
        ..options
    })
    .await;
    (harness, store)
}

fn post_as(harness: &Harness, path: &str, account: &str, body: &Value) -> reqwest::RequestBuilder {
    harness
        .client
        .post(format!("{}{path}", harness.base))
        .header("x-edge-verified", "1")
        .header("x-account-id", account)
        .header("x-edge-kind", "phone")
        .json(body)
}

async fn call(harness: &Harness, account: &str, model: &str) -> reqwest::Response {
    post_as(
        harness,
        OPENAI,
        account,
        &json!({"model": model, "input": "hi"}),
    )
    .send()
    .await
    .unwrap()
}

/// A streamed call that has started: the provider sent its first event and waits for the gate.
async fn open_stream(harness: &Harness, account: &str) -> reqwest::Response {
    let response = post_as(
        harness,
        OPENAI,
        account,
        &json!({"model": "m-stream", "input": "hi", "stream": true}),
    )
    .send()
    .await
    .unwrap();
    assert_eq!(response.status(), 200);
    response
}

/// Open the gate for every stream waiting at it, and read each to its end.
async fn finish(harness: &Harness, streams: Vec<reqwest::Response>) {
    harness.stub.gate.notify_waiters();
    for stream in streams {
        let body = stream.text().await.unwrap();
        assert!(body.contains("response.completed"), "{body}");
    }
}

#[tokio::test]
async fn the_call_past_the_cap_is_a_429_model_busy_and_a_finished_call_frees_a_slot() {
    let (harness, store) = gateway(3, 5, Options::default()).await;
    let mut streams = Vec::new();
    // Different people: the cap is the provider's, not the person's.
    for account in ["acc_a", "acc_b", "acc_c"] {
        streams.push(open_stream(&harness, account).await);
    }
    assert_eq!(store.held("stub", NOW).await, 3);

    let busy = call(&harness, "acc_d", "m-json").await;
    assert_eq!(busy.status(), 429);
    assert_eq!(busy.headers()["retry-after"], "5");
    let body: Value = busy.json().await.unwrap();
    assert_eq!(body["error"]["type"], "rate_limit_error");
    assert_eq!(body["error"]["code"], "model_busy");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("m-json")
    );
    assert!(!body.to_string().contains("acc_d"), "no account: {body}");
    assert_eq!(
        harness.stub.seen.lock().await.len(),
        3,
        "the refused call reached no provider"
    );

    finish(&harness, streams).await;
    assert_eq!(store.wait_held("stub", NOW, 0).await, 0);
    assert_eq!(call(&harness, "acc_d", "m-json").await.status(), 200);
    assert_eq!(store.wait_held("stub", NOW, 0).await, 0, "a whole answer");
}

#[tokio::test]
async fn a_client_that_leaves_frees_its_slot_and_a_provider_error_does_too() {
    let (harness, store) = gateway(1, 5, Options::default()).await;
    let stream = open_stream(&harness, "acc_a").await;
    assert_eq!(call(&harness, "acc_b", "m-json").await.status(), 429);
    drop(stream);
    assert_eq!(
        store.wait_held("stub", NOW, 0).await,
        0,
        "a caller that left"
    );
    // The provider's own refusal is passed through, and its slot is back.
    assert_eq!(call(&harness, "acc_b", "m-fail").await.status(), 429);
    assert_eq!(store.wait_held("stub", NOW, 0).await, 0, "a provider error");
    assert_eq!(call(&harness, "acc_b", "m-json").await.status(), 200);
}

#[tokio::test]
async fn the_retry_after_is_the_configured_one_and_anthropic_gets_its_shape() {
    let (harness, _) = gateway(1, 11, Options::default()).await;
    let stream = open_stream(&harness, "acc_a").await;
    let busy = post_as(
        &harness,
        "/anthropic/v1/messages",
        "acc_b",
        &json!({"model": "m-json", "max_tokens": 16, "messages": [{"role": "user", "content": "hi"}]}),
    )
    .send()
    .await
    .unwrap();
    assert_eq!(busy.status(), 429);
    assert_eq!(busy.headers()["retry-after"], "11");
    let body: Value = busy.json().await.unwrap();
    assert_eq!(body["error"]["type"], "rate_limit_error");
    assert_eq!(body["error"]["details"]["error_code"], "model_busy");
    finish(&harness, vec![stream]).await;
}

#[tokio::test]
async fn the_persons_own_cap_stays_a_different_answer() {
    let person = MemoryInFlight::new();
    let (harness, store) = gateway(
        2,
        5,
        Options {
            in_flight: Some(InFlight::new(1, person.clone(), FixedClock::at(NOW))),
            ..Options::default()
        },
    )
    .await;
    let first = open_stream(&harness, "acc_a").await;
    // The same person: their own cap speaks, with its own code and wait.
    let own = call(&harness, "acc_a", "m-json").await;
    assert_eq!(own.status(), 429);
    assert_eq!(own.headers()["retry-after"], "1");
    let body: Value = own.json().await.unwrap();
    assert_eq!(body["error"]["code"], "too_many_in_flight");
    assert_eq!(
        store.held("stub", NOW).await,
        1,
        "that refusal took no slot of the provider"
    );

    let second = open_stream(&harness, "acc_b").await;
    // Another person finds the provider full.
    let busy = call(&harness, "acc_c", "m-json").await;
    assert_eq!(busy.status(), 429);
    let body: Value = busy.json().await.unwrap();
    assert_eq!(body["error"]["code"], "model_busy");
    assert_eq!(
        person.wait_held("acc_c", NOW, 0).await,
        0,
        "the refused call gave the person's slot back"
    );
    finish(&harness, vec![first, second]).await;
}

#[tokio::test]
async fn a_provider_without_a_cap_is_not_limited() {
    let harness = start(Options::default()).await;
    let mut streams = Vec::new();
    for _ in 0..6 {
        streams.push(open_stream(&harness, "acc_a").await);
    }
    finish(&harness, streams).await;
}

#[tokio::test]
async fn a_store_that_does_not_answer_refuses_503() {
    let (harness, store) = gateway(3, 5, Options::default()).await;
    store.set_down(true);
    let refused = call(&harness, "acc_a", "m-json").await;
    assert_eq!(refused.status(), 503);
    let body: Value = refused.json().await.unwrap();
    assert_eq!(body["error"]["code"], "rate_limit_unavailable");
    assert!(harness.stub.seen.lock().await.is_empty());
}

fn prefix() -> String {
    format!(
        "gwtest-provcap-{}-{}:",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    )
}

/// One gateway whose cap of 3 is counted in `redis`, as `main` builds it (the key prefix gets `provider-`).
async fn on_redis(redis: &RedisStore, prefix: &str) -> Harness {
    let flights: Arc<dyn InFlightStore> = Arc::new(RedisInFlight::new(
        redis.clone(),
        format!("{prefix}provider-"),
    ));
    let cap = ProviderCap::new(
        "stub".to_owned(),
        3,
        5,
        flights,
        Arc::new(adam_request_verify::ports::SystemClock),
    );
    start(Options {
        provider_caps: HashMap::from([("stub".to_owned(), cap)]),
        ..Options::default()
    })
    .await
}

#[tokio::test]
async fn two_gateways_that_share_one_redis_share_the_count() {
    let url = std::env::var("ANOTHER_TEST_REDIS_URL")
        .unwrap_or_else(|_| "redis://127.0.0.1:6379/".to_owned());
    let prefix = prefix();
    let Ok(redis) =
        RedisStore::connect(&url, &prefix, Duration::from_millis(500), None, false).await
    else {
        assert!(
            std::env::var("ANOTHER_TEST_REQUIRE_REDIS").is_err(),
            "ANOTHER_TEST_REQUIRE_REDIS is set and Redis does not answer at {url}"
        );
        eprintln!("skipped: no Redis at {url}");
        return;
    };
    // Two replicas, each with its own connection and its own provider stub.
    let other = RedisStore::connect(&url, &prefix, Duration::from_millis(500), None, false)
        .await
        .unwrap();
    let one = on_redis(&redis, &prefix).await;
    let two = on_redis(&other, &prefix).await;

    let a = open_stream(&one, "acc_a").await;
    let b = open_stream(&two, "acc_b").await;
    let c = open_stream(&one, "acc_c").await;
    // The fourth call is refused by either replica, and neither stub is asked.
    for replica in [&one, &two] {
        let busy = call(replica, "acc_d", "m-json").await;
        assert_eq!(busy.status(), 429);
        let body: Value = busy.json().await.unwrap();
        assert_eq!(body["error"]["code"], "model_busy");
    }
    assert_eq!(one.stub.seen.lock().await.len(), 2);
    assert_eq!(two.stub.seen.lock().await.len(), 1);

    // One call ends on one replica; the other replica takes the slot.
    drop(b);
    let mut status = 429;
    for _ in 0..200 {
        status = call(&one, "acc_d", "m-json").await.status().as_u16();
        if status == 200 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(status, 200, "the slot b held was given back");
    finish(&one, vec![a, c]).await;
}
