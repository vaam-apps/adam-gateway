//! The cap on a person's metered calls in flight (`budget.maxInFlight`, ADR-AG-0004): the call past the cap is a 429
//! `too_many_in_flight` that reaches neither adam-treasury nor the provider; a call that ends, however it ends, gives its
//! slot back; a slot that a dead replica leaked ends with its lease; a store that does not answer refuses the call 503;
//! and a call that is not metered takes no slot. The slots are the in-memory testkit store with a fixed clock; the Redis
//! adapter has its own test (`in_flight_redis.rs`).
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "common.rs"]
mod common;

use std::sync::Arc;
use std::time::Duration;

use adam_gateway::budget::{BudgetDecision, BudgetMode, BudgetSource};
use adam_gateway::config::ModelLimitSection;
use adam_gateway::in_flight::InFlight;
use adam_gateway::store::{DEFAULT_RETENTION, MemoryResponseStore};
use adam_gateway::testkit::{AllowedScript, FakeTreasury, FixedBudget, MemoryInFlight};
use adam_gateway::usage::{UsageError, UsageEvent, UsageSink};
use adam_request_verify::testkit::{FixedClock, MemoryStore};
use async_trait::async_trait;
use common::{Harness, LimitsSetup, Options, start};
use futures_util::{SinkExt as _, StreamExt as _};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::sync::Notify;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

const NOW: i64 = 1_900_000_050;
const OPENAI: &str = "/openai/v1/responses";
const ANTHROPIC: &str = "/anthropic/v1/messages";

/// A gateway whose cap is `max`, its slots in the returned store, its clock at [`NOW`].
async fn gateway(max: u64, options: Options) -> (Harness, Arc<MemoryInFlight>, Arc<FixedClock>) {
    let store = MemoryInFlight::new();
    let clock = FixedClock::at(NOW);
    let harness = start(Options {
        in_flight: Some(InFlight::new(max, store.clone(), clock.clone())),
        ..options
    })
    .await;
    (harness, store, clock)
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

async fn status(harness: &Harness, account: &str, model: &str) -> u16 {
    call(harness, account, model).await.status().as_u16()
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
async fn the_cap_refuses_the_call_past_it_and_another_person_is_unaffected() {
    let (harness, store, _) = gateway(2, Options::default()).await;
    let first = open_stream(&harness, "acc_a").await;
    let second = open_stream(&harness, "acc_a").await;
    assert_eq!(store.held("acc_a", NOW).await, 2);

    let refused = call(&harness, "acc_a", "m-json").await;
    assert_eq!(refused.status(), 429);
    assert_eq!(refused.headers()["retry-after"], "1");
    let body: Value = refused.json().await.unwrap();
    assert_eq!(body["error"]["type"], "rate_limit_error");
    assert_eq!(body["error"]["code"], "too_many_in_flight");
    assert!(body["error"]["message"].as_str().unwrap().contains('2'));
    assert!(!body.to_string().contains("acc_a"), "no account: {body}");
    assert_eq!(
        harness.stub.seen.lock().await.len(),
        2,
        "the refused call reached no provider"
    );

    // The cap is the person's: another person is served.
    assert_eq!(status(&harness, "acc_b", "m-json").await, 200);

    // Anthropic's surface refuses in its own shape.
    let anthropic = post_as(
        &harness,
        ANTHROPIC,
        "acc_a",
        &json!({"model": "m-json", "max_tokens": 16, "messages": [{"role": "user", "content": "hi"}]}),
    )
    .send()
    .await
    .unwrap();
    assert_eq!(anthropic.status(), 429);
    let body: Value = anthropic.json().await.unwrap();
    assert_eq!(body["error"]["type"], "rate_limit_error");
    assert_eq!(body["error"]["details"]["error_code"], "too_many_in_flight");

    finish(&harness, vec![first, second]).await;
}

#[tokio::test]
async fn a_finished_call_frees_its_slot() {
    let (harness, store, _) = gateway(1, Options::default()).await;
    for _ in 0..3 {
        assert_eq!(status(&harness, "acc_a", "m-json").await, 200);
        assert_eq!(store.wait_held("acc_a", NOW, 0).await, 0, "a whole answer");
    }
    let stream = open_stream(&harness, "acc_a").await;
    assert_eq!(status(&harness, "acc_a", "m-json").await, 429);
    finish(&harness, vec![stream]).await;
    assert_eq!(
        store.wait_held("acc_a", NOW, 0).await,
        0,
        "a streamed answer"
    );
    assert_eq!(status(&harness, "acc_a", "m-json").await, 200);
}

#[tokio::test]
async fn an_error_path_frees_its_slot() {
    let (harness, store, _) = gateway(1, Options::default()).await;
    // The provider's own refusal: passed through, not metered, and the slot is back.
    assert_eq!(status(&harness, "acc_a", "m-fail").await, 429);
    assert_eq!(
        store.wait_held("acc_a", NOW, 0).await,
        0,
        "a provider error"
    );
    assert_eq!(status(&harness, "acc_a", "m-json").await, 200);
    assert_eq!(store.wait_held("acc_a", NOW, 0).await, 0);

    // A caller that leaves in the middle of a stream.
    let stream = open_stream(&harness, "acc_a").await;
    assert_eq!(store.held("acc_a", NOW).await, 1);
    drop(stream);
    assert_eq!(
        store.wait_held("acc_a", NOW, 0).await,
        0,
        "a caller that left"
    );
    assert_eq!(status(&harness, "acc_a", "m-json").await, 200);
}

#[tokio::test]
async fn a_refused_balance_frees_the_slot_it_took() {
    let budget: Arc<dyn BudgetSource> = Arc::new(FixedBudget(Ok(BudgetDecision::Exhausted)));
    let (harness, store, _) = gateway(
        1,
        Options {
            budget: Some((BudgetMode::Enforce, budget)),
            ..Options::default()
        },
    )
    .await;
    for _ in 0..3 {
        assert_eq!(status(&harness, "acc_a", "m-json").await, 402);
        assert_eq!(store.wait_held("acc_a", NOW, 0).await, 0);
    }
    assert_eq!(store.takes(), 3, "each call took a slot and gave it back");
}

#[tokio::test]
async fn the_lease_clears_a_slot_that_a_dead_replica_leaked() {
    let (harness, store, clock) = gateway(1, Options::default()).await;
    // A replica died with a call in flight: its slot stays until the lease ends.
    store.plant("acc_a", "leaked", NOW + 60).await;
    assert_eq!(status(&harness, "acc_a", "m-json").await, 429);
    clock.set(NOW + 59);
    assert_eq!(status(&harness, "acc_a", "m-json").await, 429);
    clock.set(NOW + 60);
    assert_eq!(status(&harness, "acc_a", "m-json").await, 200);
    assert_eq!(store.wait_held("acc_a", NOW + 60, 0).await, 0);
}

#[tokio::test]
async fn a_long_call_renews_its_lease_while_it_runs() {
    let store = MemoryInFlight::new();
    let clock = FixedClock::at(NOW);
    let harness = start(Options {
        // A lease of 3 seconds is renewed every second.
        in_flight: Some(InFlight::new(1, store.clone(), clock.clone()).with_lease_secs(3)),
        ..Options::default()
    })
    .await;
    let stream = open_stream(&harness, "acc_a").await;
    clock.set(NOW + 2);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(store.renewals() >= 1, "renewed: {}", store.renewals());
    // Renewed at NOW + 2, the lease runs to NOW + 5: past the first lease's end the call still holds its slot.
    assert_eq!(store.held("acc_a", NOW + 4).await, 1);
    clock.set(NOW + 4);
    assert_eq!(status(&harness, "acc_a", "m-json").await, 429);
    finish(&harness, vec![stream]).await;
    assert_eq!(store.wait_held("acc_a", NOW + 4, 0).await, 0);
}

#[tokio::test]
async fn a_store_that_does_not_answer_refuses_the_call_503_before_the_balance_and_the_provider() {
    let treasury = FakeTreasury::start(AllowedScript::Allowed).await;
    let budget = {
        use adam_billing::{Settings, Treasury};
        let timeout = Duration::from_millis(300);
        let client = Treasury::new(Settings::new(&treasury.url).timeout(timeout)).unwrap();
        Arc::new(adam_gateway::budget_treasury::TreasuryBudget::new(
            Arc::new(client),
            timeout,
        )) as Arc<dyn BudgetSource>
    };
    let (harness, store, _) = gateway(
        4,
        Options {
            budget: Some((BudgetMode::Enforce, budget)),
            ..Options::default()
        },
    )
    .await;
    store.set_down(true);
    let response = call(&harness, "acc_a", "m-json").await;
    assert_eq!(response.status(), 503);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["error"]["code"], "rate_limit_unavailable");
    assert!(harness.stub.seen.lock().await.is_empty());
    assert!(treasury.seen().await.is_empty(), "no balance check");
    store.set_down(false);
    assert_eq!(
        status(&harness, "acc_a", "m-json").await,
        200,
        "it recovers"
    );
    assert_eq!(treasury.seen().await.len(), 1);
}

#[tokio::test]
async fn the_cap_is_checked_after_the_rate_limit_and_before_the_balance() {
    let treasury = FakeTreasury::start(AllowedScript::Allowed).await;
    let budget = {
        use adam_billing::{Settings, Treasury};
        let timeout = Duration::from_millis(300);
        let client = Treasury::new(Settings::new(&treasury.url).timeout(timeout)).unwrap();
        Arc::new(adam_gateway::budget_treasury::TreasuryBudget::new(
            Arc::new(client),
            timeout,
        )) as Arc<dyn BudgetSource>
    };
    let (harness, store, _) = gateway(
        1,
        Options {
            budget: Some((BudgetMode::Enforce, budget)),
            limits: Some(LimitsSetup {
                window_secs: 60,
                default: None,
                models: [(
                    "m-json".to_owned(),
                    ModelLimitSection {
                        per_account: Some(1),
                        total: None,
                    },
                )]
                .into(),
                store: MemoryStore::new(),
                clock: FixedClock::at(NOW),
            }),
            ..Options::default()
        },
    )
    .await;
    assert_eq!(status(&harness, "acc_a", "m-json").await, 200);
    assert_eq!(store.wait_held("acc_a", NOW, 0).await, 0);
    // Over the rate limit: refused before the cap is asked.
    let limited = call(&harness, "acc_a", "m-json").await;
    assert_eq!(limited.status(), 429);
    assert_eq!(
        limited.json::<Value>().await.unwrap()["error"]["code"],
        "rate_limit_exceeded"
    );
    assert_eq!(store.takes(), 1, "the rate limit refused first");
    // Over the cap: refused before the balance is asked.
    let stream = open_stream(&harness, "acc_a").await;
    assert_eq!(treasury.seen().await.len(), 2);
    assert_eq!(status(&harness, "acc_a", "m-stream").await, 429);
    assert_eq!(
        treasury.seen().await.len(),
        2,
        "no balance check past the cap"
    );
    finish(&harness, vec![stream]).await;
}

#[tokio::test]
async fn calls_that_are_not_metered_take_no_slot() {
    let (harness, store, _) = gateway(
        1,
        Options {
            supports: vec![adam_gateway::provider::ResponsesEndpoint::InputTokens],
            ..Options::default()
        },
    )
    .await;
    // Every take would fail: a call that asked for a slot would be a 503.
    store.set_down(true);
    for path in ["/openai/v1/models", "/anthropic/v1/models"] {
        let response = harness
            .client
            .get(format!("{}{path}", harness.base))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200, "{path}");
    }
    let count = post_as(
        &harness,
        "/openai/v1/responses/input_tokens",
        "acc_a",
        &json!({"model": "m-json", "input": "hi"}),
    )
    .send()
    .await
    .unwrap();
    assert_eq!(count.status(), 200, "an input token count");
    let read = harness
        .client
        .get(format!("{}{OPENAI}/resp_abc", harness.base))
        .header("x-edge-verified", "1")
        .header("x-account-id", "acc_a")
        .header("x-edge-kind", "phone")
        .send()
        .await
        .unwrap();
    assert_ne!(read.status(), 503, "a read of a stored response");
    assert_eq!(store.takes(), 0);
}

#[tokio::test]
async fn without_the_cap_nothing_is_counted() {
    let harness = start(Options::default()).await;
    let streams = vec![
        open_stream(&harness, "acc_a").await,
        open_stream(&harness, "acc_a").await,
        open_stream(&harness, "acc_a").await,
    ];
    assert_eq!(status(&harness, "acc_a", "m-json").await, 200);
    finish(&harness, streams).await;
}

#[tokio::test]
async fn a_background_response_holds_its_slot_until_its_task_ends() {
    let responses = Arc::new(MemoryResponseStore::new(DEFAULT_RETENTION));
    let (harness, store, _) = gateway(
        1,
        Options {
            responses: Some(responses),
            ..Options::default()
        },
    )
    .await;
    let queued = post_as(
        &harness,
        OPENAI,
        "acc_a",
        &json!({"model": "m-stream", "input": "hi", "background": true}),
    )
    .send()
    .await
    .unwrap();
    assert_eq!(queued.status(), 200);
    assert_eq!(queued.json::<Value>().await.unwrap()["status"], "queued");
    // The create was answered; the task runs the call and holds the slot.
    assert_eq!(store.held("acc_a", NOW).await, 1);
    assert_eq!(status(&harness, "acc_a", "m-json").await, 429);
    // Wait until the upstream waits at the gate, then let it end.
    for _ in 0..200 {
        if !harness.stub.seen.lock().await.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    harness.stub.gate.notify_one();
    assert_eq!(store.wait_held("acc_a", NOW, 0).await, 0);
    assert_eq!(harness.usage.wait_for(1).await.len(), 1);
    assert_eq!(status(&harness, "acc_a", "m-json").await, 200);
}

#[tokio::test]
async fn each_create_of_the_websocket_mode_holds_a_slot_until_it_ends() {
    let (harness, store, _) = gateway(1, Options::default()).await;
    let url = format!(
        "{}/openai/v1/responses",
        harness.base.replacen("http", "ws", 1)
    );
    let mut request = url.into_client_request().unwrap();
    let headers = request.headers_mut();
    headers.insert("x-edge-verified", "1".parse().unwrap());
    headers.insert("x-account-id", "acc_a".parse().unwrap());
    headers.insert("x-edge-kind", "phone".parse().unwrap());
    let (mut socket, _) = connect_async(request).await.unwrap();
    socket
        .send(Message::text(
            json!({"type": "response.create", "model": "m-stream", "input": "hi"}).to_string(),
        ))
        .await
        .unwrap();
    let first = read_event(&mut socket).await;
    assert_eq!(first["type"], "response.created");
    assert_eq!(store.held("acc_a", NOW).await, 1);
    // A POST create of the same person is past the cap while the socket's create runs.
    assert_eq!(status(&harness, "acc_a", "m-json").await, 429);
    harness.stub.gate.notify_one();
    loop {
        let event = read_event(&mut socket).await;
        if event["type"] == "response.completed" {
            break;
        }
    }
    assert_eq!(store.wait_held("acc_a", NOW, 0).await, 0);
    // A second create on the same socket takes a slot again and gives it back.
    socket
        .send(Message::text(
            json!({"type": "response.create", "model": "m-json", "input": "again"}).to_string(),
        ))
        .await
        .unwrap();
    loop {
        let event = read_event(&mut socket).await;
        if event["type"] == "response.completed" {
            break;
        }
    }
    assert_eq!(store.wait_held("acc_a", NOW, 0).await, 0);
    assert_eq!(store.takes(), 3);
}

async fn read_event(socket: &mut Socket) -> Value {
    loop {
        let frame = tokio::time::timeout(Duration::from_secs(10), socket.next())
            .await
            .expect("a frame in time")
            .expect("the socket is open")
            .expect("a frame");
        if let Message::Text(text) = frame {
            return serde_json::from_str(text.as_str()).unwrap();
        }
    }
}

/// A usage sink that holds each event until the test lets it go, as a slow debit queue would.
struct HeldSink {
    gate: Notify,
    inner: adam_gateway::testkit::MemoryUsageSink,
}

#[async_trait]
impl UsageSink for HeldSink {
    async fn record(&self, event: UsageEvent) -> Result<(), UsageError> {
        self.gate.notified().await;
        self.inner.record(event).await
    }
}

#[tokio::test]
async fn the_slot_is_held_until_the_usage_event_and_so_the_debit_is_queued() {
    let sink = Arc::new(HeldSink {
        gate: Notify::new(),
        inner: adam_gateway::testkit::MemoryUsageSink::default(),
    });
    let (harness, store, _) = gateway(
        1,
        Options {
            usage: Some(sink.clone()),
            ..Options::default()
        },
    )
    .await;
    // The answer has gone, but its usage event has not reached the sink yet.
    assert_eq!(status(&harness, "acc_a", "m-json").await, 200);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(store.held("acc_a", NOW).await, 1);
    assert_eq!(status(&harness, "acc_a", "m-json").await, 429);
    sink.gate.notify_one();
    assert_eq!(store.wait_held("acc_a", NOW, 0).await, 0);
    assert_eq!(sink.inner.wait_for(1).await.len(), 1);
}
