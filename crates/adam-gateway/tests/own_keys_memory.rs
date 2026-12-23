//! The limit on the memory that calls on a person's own models hold at once on one replica (`ownKeys.maxMemoryBytes`): a call that does
//! not fit is refused with a retryable `429 model_busy` before the provider is asked, gives its booking back, and leaves platform calls
//! alone.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "common.rs"]
mod common;
#[path = "support/own_calls.rs"]
mod own_calls_support;

use std::time::Duration;

use adam_gateway::own_keys::OwnProvider;
use common::Options;
use own_calls_support::*;
use serde_json::json;

const RESPONSES: &str = "/openai/v1/responses";

/// A rig whose own calls may hold 1.5 MiB at once: one small streamed call (1 MiB and its request) fits, a second does not.
async fn small() -> Rig {
    rig_full(
        Duration::from_secs(60),
        Options::default(),
        true,
        Some(3 << 19),
    )
    .await
}

async fn wait_for_hits(r: &Rig, hits: usize) {
    for _ in 0..500 {
        if r.fake.hits() == hits {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the provider was not asked {hits} times");
}

/// A call that does not fit is refused before the provider is asked, with a retryable error, and its booking is given back. When the
/// first call ends, the next one is served.
#[tokio::test]
async fn a_call_that_does_not_fit_is_refused_and_can_be_retried() {
    let r = small().await;
    let p = OwnProvider::Openai;
    let gate = name(p, "gate");
    let first = async { r.responses(&gate, true).await };
    let rest = async {
        wait_for_hits(&r, 1).await;
        let booked = r.day_tokens(p).await;
        let refused = r.responses(&name(p, "ok"), true).await;
        assert_eq!(refused.status, 429, "{}", refused.text);
        assert_eq!(refused.json()["error"]["code"], "model_busy");
        assert_eq!(refused.headers["retry-after"], "5");
        assert_eq!(r.fake.hits(), 1, "the provider was asked");
        assert_eq!(
            r.day_tokens(p).await,
            booked,
            "the booking was not given back"
        );
        r.fake.open();
    };
    let (first, ()) = tokio::join!(first, rest);
    assert_eq!(first.status, 200);
    r.wait_day_tokens(p, 150).await;
    let next = r.responses(&name(p, "ok"), true).await;
    assert_eq!(next.status, 200, "{}", next.text);
}

/// A platform call is not counted against the limit and is served while own calls fill it.
#[tokio::test]
async fn a_platform_call_is_served_while_own_calls_fill_the_limit() {
    let r = small().await;
    let gate = name(OwnProvider::Openai, "gate");
    let first = async { r.responses(&gate, true).await };
    let rest = async {
        wait_for_hits(&r, 1).await;
        let platform = r
            .call_at(
                RESPONSES,
                ALICE,
                ALICE,
                &json!({"model": "m-json", "input": "hello"}),
            )
            .await;
        assert_eq!(platform.status, 200, "{}", platform.text);
        r.fake.open();
    };
    let (first, ()) = tokio::join!(first, rest);
    assert_eq!(first.status, 200);
}

/// A call that is larger than the whole limit is not refused for ever: alone, it is served.
#[tokio::test]
async fn a_call_larger_than_the_limit_is_served_when_it_is_alone() {
    let r = rig_full(
        Duration::from_secs(60),
        Options::default(),
        true,
        Some(1 << 20),
    )
    .await;
    let p = OwnProvider::Openai;
    let reply = r
        .call_at(
            RESPONSES,
            ALICE,
            ALICE,
            &json!({"model": name(p, "ok"), "input": "x".repeat(2 << 20)}),
        )
        .await;
    assert_eq!(
        reply.status,
        200,
        "{}",
        &reply.text[..reply.text.len().min(200)]
    );
}

/// An unstreamed call holds the answer it assembles, so it counts for more: here it fills the limit where a streamed one leaves room.
#[tokio::test]
async fn an_unstreamed_call_counts_the_answer_it_assembles() {
    let r = rig_full(
        Duration::from_secs(60),
        Options::default(),
        true,
        Some(19 << 20),
    )
    .await;
    let p = OwnProvider::Openai;
    let gate = name(p, "gate");
    let first = async { r.responses(&gate, false).await };
    let rest = async {
        wait_for_hits(&r, 1).await;
        let refused = r.responses(&name(p, "ok"), false).await;
        assert_eq!(refused.status, 429, "{}", refused.text);
        let streamed = r.responses(&name(p, "ok"), true).await;
        assert_eq!(streamed.status, 200, "{}", streamed.text);
        r.fake.open();
    };
    let (first, ()) = tokio::join!(first, rest);
    assert_eq!(first.status, 200);
}
