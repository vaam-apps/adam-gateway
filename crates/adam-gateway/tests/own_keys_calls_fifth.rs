//! The call path of a person's own model, fifth round: what a forget keeps, a call that ends after a forget, an unstreamed call that goes on
//! after its caller has left, and the content that still counted 0 on a cut stream.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "common.rs"]
mod common;
#[path = "support/own_calls.rs"]
mod own_calls_support;

use std::time::Duration;

use adam_gateway::own_keys::OwnProvider;
use adam_gateway::own_keys::directory::OwnKeyDirectory;
use futures_util::StreamExt as _;
use own_calls_support::*;
use serde_json::json;

const RESPONSES: &str = "/openai/v1/responses";

async fn wait_for_the_provider(r: &Rig) {
    for _ in 0..500 {
        if r.fake.hits() == 1 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// SECURITY (1). A forget of one provider keeps the day's counter: forgetting a key and checking it again does not restart the cap.
#[tokio::test]
async fn a_forget_and_a_check_do_not_restart_the_cap() {
    let r = rig().await;
    let p = OwnProvider::Openai;
    r.dir.set_cap(ALICE, p, Some(100)).await.unwrap();
    r.dir
        .add_tokens(ALICE, p, &name(p, "ok"), "20261222", "2026-12", 100)
        .await
        .unwrap();
    assert_eq!(r.responses(&name(p, "ok"), false).await.status, 429);
    // What the orchestrator does when it puts the old key back: forget, then check, with the same cap.
    r.keys.forget(ALICE, "openai").await.unwrap();
    let (_, stamp) = r.dir.get_stamped(ALICE, p).await.unwrap();
    let again = entry(p, &["ok"], 1, Some(100));
    assert!(r.dir.put_checked(ALICE, p, &stamp, &again).await.unwrap());
    assert_eq!(r.day_tokens(p).await, 100, "the forget deleted the counter");
    let reply = r.responses(&name(p, "ok"), false).await;
    assert_eq!(reply.status, 429, "the cap restarted: {}", reply.text);
}

/// SECURITY (1, 2). Only forget-all erases the counters and the meter, and a call that ends after it brings none of them back.
#[tokio::test]
async fn forget_all_erases_the_counters_and_the_meter_and_a_late_call_brings_nothing_back() {
    let r = rig().await;
    let model = name(OwnProvider::Openai, "gate");
    let calling = async { r.responses(&model, true).await };
    let erasing = async {
        wait_for_the_provider(&r).await;
        r.keys.forget_all(ALICE).await.unwrap();
        r.fake.open();
    };
    let (reply, ()) = tokio::join!(calling, erasing);
    assert_eq!(reply.status, 200);
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(r.day_tokens(OwnProvider::Openai).await, 0);
    assert!(r.dir.served(ALICE, "2026-12").await.unwrap().is_empty());
    assert!(
        r.dir
            .get(ALICE, OwnProvider::Openai)
            .await
            .unwrap()
            .is_none()
    );
}

/// SECURITY (1, 2). A call that ends after the forget of its provider still counts: in the day's counter and in what was served.
#[tokio::test]
async fn a_call_that_ends_after_a_forget_still_counts_and_is_served() {
    let r = rig().await;
    let model = name(OwnProvider::Openai, "gate");
    let calling = async { r.responses(&model, true).await };
    let forgetting = async {
        wait_for_the_provider(&r).await;
        r.keys.forget(ALICE, "openai").await.unwrap();
        r.fake.open();
    };
    let (reply, ()) = tokio::join!(calling, forgetting);
    assert_eq!(reply.status, 200);
    assert_eq!(r.wait_day_tokens(OwnProvider::Openai, 150).await, 150);
    for _ in 0..100 {
        if !r.dir.served(ALICE, "2026-12").await.unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(r.dir.served(ALICE, "2026-12").await.unwrap()[&model], 150);
}

/// SECURITY (3). An unstreamed call is streamed upstream: it stops with its caller, and what arrived is counted.
#[tokio::test]
async fn an_unstreamed_call_goes_upstream_streamed_and_is_counted_when_its_caller_leaves() {
    let r = rig().await;
    let model = name(OwnProvider::Openai, "big");
    let client = reqwest::Client::builder()
        .timeout(Duration::from_millis(800))
        .build()
        .unwrap();
    let gone = client
        .post(format!("{}{RESPONSES}", r.harness.base))
        .header("x-edge-verified", "1")
        .header("x-account-id", ALICE)
        .header("x-edge-sub", ALICE)
        .json(&json!({"model": model, "input": "hello there"}))
        .send()
        .await;
    assert!(gone.is_err(), "the caller gave up");
    let seen = r.fake.seen.lock().await.clone();
    assert_eq!(
        seen[0].body["stream"], true,
        "the provider was asked to stream"
    );
    // 400 pieces of 100 bytes had come: 10,000 tokens, and the booking.
    let counted = r.wait_day_tokens(OwnProvider::Openai, 10_000).await;
    assert!(counted >= 10_000, "counted {counted}");
}

/// SECURITY (3). The whole answer of an unstreamed call is what the provider sent as its last event.
#[tokio::test]
async fn an_unstreamed_answer_is_assembled_from_the_stream() {
    let r = rig().await;
    let reply = r.responses(&name(OwnProvider::Openai, "ok"), false).await;
    assert_eq!(reply.status, 200);
    let body = reply.json();
    assert_eq!(body["object"], "response");
    assert_eq!(body["status"], "completed");
    assert_eq!(body["usage"]["total_tokens"], 150);
    assert_eq!(body["output"][0]["content"][0]["text"], "the answer");
    assert_eq!(r.fake.seen.lock().await[0].body["stream"], true);
    assert_eq!(r.wait_day_tokens(OwnProvider::Openai, 150).await, 150);
}

async fn leave_after_provider_done(r: &Rig, model: &str) {
    let hits = r.fake.hits();
    let response = r
        .harness
        .client
        .post(format!("{}{RESPONSES}", r.harness.base))
        .header("x-edge-verified", "1")
        .header("x-account-id", ALICE)
        .header("x-edge-sub", ALICE)
        .json(&json!({"model": model, "input": "hello there", "stream": true}))
        .send()
        .await
        .unwrap();
    let mut body = response.bytes_stream();
    // The stream breaks by itself; read until it does, or until it has been quiet.
    while let Ok(Some(Ok(_))) = tokio::time::timeout(Duration::from_millis(900), body.next()).await
    {
    }
    assert!(r.fake.hits() > hits);
}

/// SECURITY (4). Every kind of finished item counts every string in it, except its ids and types; an image counts a flat amount.
#[tokio::test]
async fn every_finished_item_counts_all_its_strings_and_an_image_a_flat_amount() {
    for kind in ["interp", "mcp", "patch", "shell", "encrypted", "refusal"] {
        let r = rig().await;
        leave_after_provider_done(&r, &name(OwnProvider::Openai, &format!("item-{kind}"))).await;
        // 40,000 bytes are 10,000 tokens.
        let counted = r.wait_day_tokens(OwnProvider::Openai, 10_000).await;
        assert!(counted >= 10_000, "{kind}: counted {counted}");
    }
    // An image, whatever its size: 1,000 tokens, not the 100,000 of its base64.
    let r = rig().await;
    leave_after_provider_done(&r, &name(OwnProvider::Openai, "item-image")).await;
    let counted = r.wait_day_tokens(OwnProvider::Openai, 1_000).await;
    assert!(
        (1_000..2_000).contains(&counted),
        "an image counted {counted}"
    );
    // Partial images: 1,000 each.
    let r = rig().await;
    leave_after_provider_done(&r, &name(OwnProvider::Openai, "partialimages")).await;
    let counted = r.wait_day_tokens(OwnProvider::Openai, 3_000).await;
    assert!(
        (3_000..4_000).contains(&counted),
        "three partial images counted {counted}"
    );
}

/// SECURITY (4). An event whose `delta` is an object counts every string in it.
#[tokio::test]
async fn an_object_delta_counts_its_strings() {
    let r = rig().await;
    let model = name(OwnProvider::Openai, "objectdelta");
    let response = r
        .harness
        .client
        .post(format!("{}{RESPONSES}", r.harness.base))
        .header("x-edge-verified", "1")
        .header("x-account-id", ALICE)
        .header("x-edge-sub", ALICE)
        .json(&json!({"model": model, "input": "hello there", "stream": true}))
        .send()
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(700)).await;
    drop(response);
    let counted = r.wait_day_tokens(OwnProvider::Openai, 10_000).await;
    assert!(counted >= 10_000, "counted {counted}");
}
