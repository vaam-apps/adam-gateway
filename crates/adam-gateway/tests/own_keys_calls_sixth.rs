//! The call path of a person's own model, sixth round: an unstreamed answer is counted before it is returned, the read stops at the last
//! event, an assembled answer has the limits of one event, a provider that refuses to stream is asked once more unstreamed, a correction
//! names the counter its booking is on, and two kinds of content that counted too much on a cut stream.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "common.rs"]
mod common;
#[path = "support/own_calls.rs"]
mod own_calls_support;

use std::sync::atomic::Ordering;
use std::time::Duration;

use adam_gateway::own_keys::OwnProvider;
use adam_gateway::own_keys::directory::{MemoryDirectory, OwnKeyDirectory, Reserve};
use futures_util::StreamExt as _;
use own_calls_support::*;
use serde_json::json;

const NOT_DONE: &str = "the settlement was cancelled with the caller";

const RESPONSES: &str = "/openai/v1/responses";

fn cid_of(booked: Reserve) -> String {
    match booked {
        Reserve::Booked(cid) => cid,
        other => panic!("not booked: {other:?}"),
    }
}

/// (1) An unstreamed answer is counted before it is returned: with a slow counter, the next call of the same run still sees it.
#[tokio::test]
async fn an_unstreamed_answer_is_counted_before_it_is_returned() {
    let r = rig().await;
    let p = OwnProvider::Openai;
    r.dir.set_cap(ALICE, p, Some(100)).await.unwrap();
    r.meter.adjust_delay_ms.store(150, Ordering::SeqCst);
    let first = r.responses(&name(p, "ok"), false).await;
    assert_eq!(first.status, 200, "{}", first.text);
    // The provider counted 150; the cap is 100. No wait: the next call comes at once.
    let second = r.responses(&name(p, "ok"), false).await;
    assert_eq!(
        second.status, 429,
        "the first answer was returned before it was counted: {}",
        second.text
    );
    assert_eq!(r.fake.hits(), 1, "the provider was not asked again");
}

/// A caller who leaves while the counter is written does not cancel the write: the correction and `served` are made all the same.
#[tokio::test]
async fn a_caller_who_leaves_during_the_counter_write_still_counts() {
    let r = rig().await;
    let p = OwnProvider::Openai;
    r.meter.adjust_delay_ms.store(500, Ordering::SeqCst);
    let client = reqwest::Client::builder()
        .timeout(Duration::from_millis(250))
        .build()
        .unwrap();
    let gone = client
        .post(format!("{}{RESPONSES}", r.harness.base))
        .header("x-edge-verified", "1")
        .header("x-account-id", ALICE)
        .header("x-edge-sub", ALICE)
        .json(&json!({"model": name(p, "ok"), "input": "hello there"}))
        .send()
        .await;
    assert!(gone.is_err(), "the caller left during the write");
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert_eq!(r.day_tokens(p).await, 150, "{NOT_DONE}");
    assert_eq!(
        r.dir.served(ALICE, "2026-12").await.unwrap()[&name(p, "ok")],
        150,
        "{NOT_DONE}"
    );
}

/// (2) The read ends with the answer: a provider that breaks the connection after its last event does not turn a complete answer into a 502.
#[tokio::test]
async fn a_connection_that_breaks_after_the_last_event_is_not_a_failure() {
    let r = rig().await;
    let p = OwnProvider::Openai;
    let reply = r.responses(&name(p, "breakafter"), false).await;
    assert_eq!(reply.status, 200, "{}", reply.text);
    assert_eq!(reply.json()["status"], "completed");
    assert_eq!(r.wait_day_tokens(p, 150).await, 150);
}

/// (2) A provider that holds the connection open after its last event does not make the caller wait.
#[tokio::test]
async fn a_provider_that_holds_the_connection_after_the_last_event_does_not_hold_the_caller() {
    let r = rig().await;
    let p = OwnProvider::Openai;
    let reply = tokio::time::timeout(
        Duration::from_secs(5),
        r.responses(&name(p, "gate2"), false),
    )
    .await
    .expect("the caller waited for a provider that had finished");
    assert_eq!(reply.status, 200, "{}", reply.text);
    assert_eq!(r.wait_day_tokens(p, 150).await, 150);
}

/// (3) A final answer of 9 MiB in one event is returned.
#[tokio::test]
async fn a_nine_mebibyte_answer_is_returned() {
    let r = rig().await;
    let reply = r.responses(&name(OwnProvider::Openai, "huge"), false).await;
    assert_eq!(
        reply.status,
        200,
        "{}",
        &reply.text[..reply.text.len().min(200)]
    );
    assert!(reply.text.len() > 9 << 20);
}

/// (3) 70 MiB of deltas and a small final answer: the answer is returned and counted as the provider counted it, not by the deltas.
#[tokio::test]
async fn seventy_mebibytes_of_deltas_do_not_fail_the_call_or_book_the_deltas() {
    let r = rig().await;
    let p = OwnProvider::Openai;
    let reply = r.responses(&name(p, "manydeltas"), false).await;
    assert_eq!(
        reply.status,
        200,
        "{}",
        &reply.text[..reply.text.len().min(200)]
    );
    assert_eq!(r.wait_day_tokens(p, 150).await, 150);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(r.day_tokens(p).await, 150, "the deltas were counted");
}

/// A provider that refuses to stream is not asked again: a 400 stays a 400.
#[tokio::test]
async fn another_400_is_not_asked_again() {
    let r = rig().await;
    let reply = r.responses(&name(OwnProvider::Openai, "e400"), false).await;
    assert_eq!(reply.status, 400);
    assert_eq!(r.fake.hits(), 1);
}

/// A caller who has a streamed call is not asked again either: the provider's refusal is what it is.
#[tokio::test]
async fn a_streaming_caller_is_not_asked_again() {
    let r = rig().await;
    let reply = r
        .responses(&name(OwnProvider::Openai, "nostream"), true)
        .await;
    assert_eq!(reply.status, 400);
    assert_eq!(r.fake.hits(), 1);
}

/// (5) A correction names the counter its booking was on: book 5,000, forget all, add the key again, book 900.
#[tokio::test]
async fn a_correction_of_an_erased_counter_does_not_touch_the_new_one() {
    let dir = MemoryDirectory::new();
    let p = OwnProvider::Openai;
    let old = entry(p, &["ok"], 1, None);
    dir.put(ALICE, p, &old).await.unwrap();
    let old_eid = dir.get(ALICE, p).await.unwrap().unwrap().eid;
    let old_cid = cid_of(
        dir.reserve_day(ALICE, p, "20261222", 5000, &old_eid)
            .await
            .unwrap(),
    );
    dir.remove_person(ALICE).await.unwrap();
    dir.put(ALICE, p, &old).await.unwrap();
    let eid = dir.get(ALICE, p).await.unwrap().unwrap().eid;
    let cid = cid_of(
        dir.reserve_day(ALICE, p, "20261222", 900, &eid)
            .await
            .unwrap(),
    );
    assert_ne!(old_cid, cid);
    dir.adjust_day(ALICE, p, "20261222", -4900, &old_cid)
        .await
        .unwrap();
    dir.add_served(ALICE, p, &name(p, "ok"), "2026-12", 100, &old_cid)
        .await
        .unwrap();
    assert_eq!(dir.day_tokens(ALICE, p, "20261222").await.unwrap(), 900);
    assert!(dir.served(ALICE, "2026-12").await.unwrap().is_empty());
    dir.adjust_day(ALICE, p, "20261222", -300, &cid)
        .await
        .unwrap();
    assert_eq!(dir.day_tokens(ALICE, p, "20261222").await.unwrap(), 600);
    // A forget of this one provider keeps the counter and its id.
    dir.remove(ALICE, p).await.unwrap();
    dir.put(ALICE, p, &old).await.unwrap();
    let eid = dir.get(ALICE, p).await.unwrap().unwrap().eid;
    assert_eq!(
        cid_of(
            dir.reserve_day(ALICE, p, "20261222", 1, &eid)
                .await
                .unwrap()
        ),
        cid
    );
}

/// (5) The same through a call: a call in flight when the person forgets everything and adds the key again does not correct the new counter.
#[tokio::test]
async fn a_call_in_flight_over_a_forget_all_does_not_correct_the_next_counter() {
    let r = rig().await;
    let p = OwnProvider::Openai;
    let model = name(p, "gate");
    let calling = async { r.responses(&model, true).await };
    let erasing = async {
        for _ in 0..500 {
            if r.fake.hits() == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        r.keys.forget_all(ALICE).await.unwrap();
        let again = entry(p, &["ok", "gate"], 1, None);
        r.dir.put(ALICE, p, &again).await.unwrap();
        let eid = r.dir.get(ALICE, p).await.unwrap().unwrap().eid;
        assert!(matches!(
            r.dir
                .reserve_day(ALICE, p, "20261222", 900, &eid)
                .await
                .unwrap(),
            Reserve::Booked(_)
        ));
        r.fake.open();
    };
    let (reply, ()) = tokio::join!(calling, erasing);
    assert_eq!(reply.status, 200);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        r.day_tokens(p).await,
        900,
        "the old call corrected the new counter"
    );
    assert!(r.dir.served(ALICE, "2026-12").await.unwrap().is_empty());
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
    while let Ok(Some(Ok(_))) = tokio::time::timeout(Duration::from_millis(900), body.next()).await
    {
    }
    assert!(r.fake.hits() > hits);
}

/// (6) Log probabilities are not content: 40,000 bytes of them do not count.
#[tokio::test]
async fn log_probabilities_are_not_counted() {
    let r = rig().await;
    let p = OwnProvider::Openai;
    leave_after_provider_done(&r, &name(p, "item-logprobs")).await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    let counted = r.day_tokens(p).await;
    assert!(counted < 1_000, "the log probabilities counted: {counted}");
}

/// (6) A picture given as a data URL is one image, not its length.
#[tokio::test]
async fn a_data_url_image_counts_as_one_image() {
    let r = rig().await;
    let p = OwnProvider::Openai;
    leave_after_provider_done(&r, &name(p, "item-dataimage")).await;
    let counted = r.wait_day_tokens(p, 1_000).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let counted = counted.max(r.day_tokens(p).await);
    assert!(
        (1_000..2_000).contains(&counted),
        "a data URL counted {counted}"
    );
}

/// An unstreamed call that ends with `response.incomplete` is assembled, and counted by what the provider reported.
#[tokio::test]
async fn an_unstreamed_incomplete_answer_is_assembled() {
    let r = rig().await;
    let p = OwnProvider::Openai;
    let reply = r.responses(&name(p, "incomplete"), false).await;
    assert_eq!(reply.status, 200, "{}", reply.text);
    assert_eq!(reply.json()["status"], "incomplete");
    assert_eq!(r.wait_day_tokens(p, 150).await, 150);
}

/// An unstreamed call that ends with `response.failed` returns the failed answer with the provider's words replaced.
#[tokio::test]
async fn an_unstreamed_failed_answer_is_assembled_without_the_providers_words() {
    let r = rig().await;
    let p = OwnProvider::Openai;
    let reply = r.responses(&name(p, "efailed"), false).await;
    assert_eq!(reply.status, 200, "{}", reply.text);
    assert_eq!(reply.json()["status"], "failed");
    assert!(!reply.text.contains("Incorrect API key"), "{}", reply.text);
    assert!(!reply.text.contains(KEY), "{}", reply.text);
}

/// One event of an assembled call is at most 16 MiB: above it the caller gets the error of an unreachable provider, and what arrived
/// is counted (the booking stays).
#[tokio::test]
async fn an_event_over_the_limit_is_refused_and_counted() {
    let r = rig().await;
    let p = OwnProvider::Openai;
    let reply = r.responses(&name(p, "toohuge"), false).await;
    assert_eq!(
        reply.status,
        502,
        "{}",
        &reply.text[..reply.text.len().min(200)]
    );
    assert_eq!(reply.json()["error"]["code"], "provider_unavailable");
    assert!(r.wait_day_tokens(p, 1).await >= 1);
}

/// Only `data:image/<type>;base64,` and base64 characters is one flat image; any other text that starts with `data:image` counts by
/// its length.
#[tokio::test]
async fn text_that_only_starts_like_a_data_url_counts_by_its_length() {
    let r = rig().await;
    let p = OwnProvider::Openai;
    leave_after_provider_done(&r, &name(p, "item-fakeimage")).await;
    let counted = r.wait_day_tokens(p, 100_000).await;
    assert!(counted >= 100_000, "counted {counted}");
}
