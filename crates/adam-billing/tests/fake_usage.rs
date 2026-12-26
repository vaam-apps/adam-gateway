//! The fake takes usage once by event id, as adam-treasury does, and fails as a test says.
#![allow(clippy::unwrap_used)]

use adam_billing::{Billing, Caller, ErrorClass, FakeBilling, MeteredUsage, Stamp};

fn event(id: &str) -> MeteredUsage {
    MeteredUsage {
        event_id: id.to_owned(),
        owner: "u1".to_owned(),
        member: "u1".to_owned(),
        budget: None,
        meter: "tokens.input".to_owned(),
        quantity: 5,
        dimensions: vec![("model".to_owned(), "m".to_owned())],
        occurred_at: "2026-12-03T10:00:00Z".parse().unwrap(),
    }
}

#[tokio::test]
async fn a_repeat_of_an_event_is_a_replay_and_books_it_once() {
    let fake = FakeBilling::new();
    let who = Caller::Edge(Stamp::person("u1"));
    let first = fake
        .record_usage(&who, &[event("a"), event("b")])
        .await
        .unwrap();
    assert_eq!((first.accepted, first.replayed), (2, 0));
    let again = fake
        .record_usage(&who, &[event("b"), event("c")])
        .await
        .unwrap();
    assert_eq!((again.accepted, again.replayed), (1, 1));
    let ids: Vec<String> = fake
        .recorded()
        .await
        .into_iter()
        .map(|e| e.event_id)
        .collect();
    assert_eq!(ids, ["a", "b", "c"]);
}

#[tokio::test]
async fn a_down_fake_fails_and_books_nothing() {
    let fake = FakeBilling::new();
    fake.down.store(true, std::sync::atomic::Ordering::SeqCst);
    let error = fake
        .record_usage(&Caller::Edge(Stamp::person("u1")), &[event("a")])
        .await
        .unwrap_err();
    assert_eq!(error.class(), ErrorClass::Unavailable);
    assert!(fake.recorded().await.is_empty());
}
