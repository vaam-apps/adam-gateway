//! The debit (ADR-0058, amended 2026-12-03: "Gateway debits"): after each metered answer the gateway hands adam-treasury the
//! call's tokens, once by the call's event id, off the answer's path, and keeps trying while adam-treasury is down.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "common.rs"]
mod common;

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use adam_billing::{Billing, Call, ErrorClass, FakeBilling, MeteredUsage};
use adam_gateway::debit::{DebitQueue, DebitSettings, DebitingSink};
use adam_gateway::telemetry::Pipelines;
use adam_gateway::testkit::MemoryUsageSink;
use common::{Harness, Options, start};
use opentelemetry_sdk::logs::InMemoryLogExporter;
use opentelemetry_sdk::metrics::InMemoryMetricExporter;
use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData};
use opentelemetry_sdk::trace::InMemorySpanExporter;
use serde_json::json;

/// What the stub's usage says for a whole answer: 1000 prompt tokens, 400 of them cached, 500 output tokens.
const FRESH: i64 = 600;
const CACHED: i64 = 400;
const OUTPUT: i64 = 500;

struct World {
    harness: Harness,
    billing: Arc<FakeBilling>,
    queue: DebitQueue,
    log: Arc<MemoryUsageSink>,
    metrics: InMemoryMetricExporter,
}

fn fast() -> DebitSettings {
    DebitSettings {
        initial_backoff: Duration::from_millis(20),
        max_backoff: Duration::from_millis(40),
        flush_timeout: Duration::from_secs(5),
        ..DebitSettings::default()
    }
}

async fn world(settings: DebitSettings) -> World {
    let metrics = InMemoryMetricExporter::default();
    let pipelines = Pipelines::with_exporters(
        "test",
        InMemorySpanExporter::default(),
        metrics.clone(),
        InMemoryLogExporter::default(),
    );
    let billing = Arc::new(FakeBilling::new());
    let queue = DebitQueue::spawn(billing.clone(), settings, pipelines.telemetry());
    let log = Arc::new(MemoryUsageSink::default());
    let harness = start(Options {
        usage: Some(Arc::new(DebitingSink::new(log.clone(), queue.clone()))),
        pipelines: Some(pipelines),
        ..Options::default()
    })
    .await;
    World {
        harness,
        billing,
        queue,
        log,
        metrics,
    }
}

impl World {
    async fn call(&self, path: &str, body: serde_json::Value) -> u16 {
        let response = self.harness.post(path, &body).send().await.unwrap();
        let status = response.status().as_u16();
        let _ = response.bytes().await;
        status
    }

    /// The sum of `llm_debit_total` for `outcome`.
    fn debits(&self, outcome: &str) -> u64 {
        self.harness.pipelines.flush();
        let mut total = 0;
        for resource in self.metrics.get_finished_metrics().unwrap() {
            for scope in resource.scope_metrics() {
                for metric in scope.metrics() {
                    if metric.name() != "llm_debit_total" {
                        continue;
                    }
                    if let AggregatedMetrics::U64(MetricData::Sum(sum)) = metric.data() {
                        for point in sum.data_points() {
                            if point.attributes().any(|kv| {
                                kv.key.as_str() == "outcome" && kv.value.as_str() == outcome
                            }) {
                                total = total.max(point.value());
                            }
                        }
                    }
                }
            }
        }
        total
    }

    async fn wait_recorded(&self, count: usize) -> Vec<MeteredUsage> {
        for _ in 0..300 {
            let recorded = self.billing.recorded().await;
            if recorded.len() >= count {
                return recorded;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        self.billing.recorded().await
    }
}

fn quantities(events: &[MeteredUsage]) -> Vec<(String, i64)> {
    let mut shown: Vec<(String, i64)> = events
        .iter()
        .map(|e| (e.meter.clone(), e.quantity))
        .collect();
    shown.sort();
    shown
}

fn expected() -> Vec<(String, i64)> {
    vec![
        ("tokens.cached".to_owned(), CACHED),
        ("tokens.input".to_owned(), FRESH),
        ("tokens.output".to_owned(), OUTPUT),
    ]
}

#[tokio::test]
async fn a_whole_answer_is_debited_once_with_the_callers_account_the_model_and_the_gateways_event_id()
 {
    let w = world(fast()).await;
    let status = w
        .call(
            "/openai/v1/responses",
            json!({"model": "m-json", "input": "hi"}),
        )
        .await;
    assert_eq!(status, 200);
    let log = w.log.wait_for(1).await;
    let recorded = w.wait_recorded(3).await;
    assert_eq!(quantities(&recorded), expected());
    for event in &recorded {
        assert_eq!(
            (event.owner.as_str(), event.member.as_str()),
            ("acc_test", "acc_test")
        );
        assert_eq!(
            event.dimensions,
            [("model".to_owned(), "m-json".to_owned())]
        );
        assert!(
            event.event_id.starts_with(&format!("{}:", log[0].event_id)),
            "{event:?}"
        );
    }
    let calls = w.billing.calls().await;
    assert_eq!(calls.len(), 1, "one call to adam-treasury for the answer");
    assert!(matches!(&calls[0], Call::RecordUsage(events, Some(_)) if events.len() == 3));
    w.queue.flush().await;
    assert_eq!(w.debits("recorded"), 1);
}

#[tokio::test]
async fn a_streamed_answer_and_the_anthropic_surface_are_debited_too() {
    let w = world(fast()).await;
    w.harness.stub.gate.notify_one();
    let streamed = w
        .call(
            "/openai/v1/responses",
            json!({"model": "m-stream", "input": "hi", "stream": true}),
        )
        .await;
    assert_eq!(streamed, 200);
    let messages = w
        .call(
            "/anthropic/v1/messages",
            json!({"model": "m-json", "max_tokens": 64, "messages": [{"role": "user", "content": "hi"}]}),
        )
        .await;
    assert_eq!(messages, 200);
    let recorded = w.wait_recorded(6).await;
    assert_eq!(recorded.len(), 6, "{recorded:?}");
    let models: std::collections::BTreeSet<&str> = recorded
        .iter()
        .map(|e| e.dimensions[0].1.as_str())
        .collect();
    assert_eq!(
        models.into_iter().collect::<Vec<_>>(),
        ["m-json", "m-stream"]
    );
}

#[tokio::test]
async fn a_provider_error_is_not_debited() {
    let w = world(fast()).await;
    let status = w
        .call(
            "/openai/v1/responses",
            json!({"model": "m-fail", "input": "hi"}),
        )
        .await;
    assert_ne!(status, 200);
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(w.billing.calls().await.is_empty());
    assert!(w.log.events().await.is_empty());
}

#[tokio::test]
async fn treasury_down_neither_slows_nor_fails_the_answer_and_the_debit_lands_when_it_is_back() {
    let w = world(fast()).await;
    w.billing.down.store(true, Ordering::SeqCst);
    let started = Instant::now();
    let status = w
        .call(
            "/openai/v1/responses",
            json!({"model": "m-json", "input": "hi"}),
        )
        .await;
    assert_eq!(status, 200);
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "the answer did not wait for the debit"
    );
    w.log.wait_for(1).await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(w.billing.recorded().await.is_empty());
    assert!(w.queue.pending() >= 1, "the debit waits in the queue");
    let tried = w.billing.calls().await.len();
    assert!(tried >= 2, "it was sent again with a backoff: {tried}");
    w.billing.down.store(false, Ordering::SeqCst);
    let recorded = w.wait_recorded(3).await;
    assert_eq!(quantities(&recorded), expected());
    w.queue.flush().await;
    assert_eq!(w.queue.pending(), 0);
    assert_eq!(w.debits("recorded"), 1);
}

#[tokio::test]
async fn a_refusal_that_retrying_does_not_change_is_dropped_once_and_counted() {
    let w = world(fast()).await;
    *w.billing.failure.lock().await = Some(ErrorClass::Invalid);
    let status = w
        .call(
            "/openai/v1/responses",
            json!({"model": "m-json", "input": "hi"}),
        )
        .await;
    assert_eq!(status, 200);
    w.queue.flush().await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(w.billing.calls().await.len(), 1, "no retry of a refusal");
    assert_eq!(w.debits("refused"), 1);
    assert!(w.billing.recorded().await.is_empty());
}

#[tokio::test]
async fn a_full_queue_drops_the_event_counts_it_and_never_blocks() {
    let w = world(DebitSettings {
        queue_capacity: 1,
        concurrency: 1,
        ..fast()
    })
    .await;
    w.billing.down.store(true, Ordering::SeqCst);
    for _ in 0..5 {
        let status = w
            .call(
                "/openai/v1/responses",
                json!({"model": "m-json", "input": "hi"}),
            )
            .await;
        assert_eq!(status, 200);
    }
    w.log.wait_for(5).await;
    assert_eq!(
        w.log.events().await.len(),
        5,
        "the usage log keeps every event"
    );
    // One is being sent, one waits; the other three were dropped.
    assert!(w.debits("dropped") >= 3, "dropped {}", w.debits("dropped"));
    assert!(w.queue.pending() <= 2);
}

#[tokio::test]
async fn the_same_event_sent_twice_books_once() {
    let w = world(fast()).await;
    let status = w
        .call(
            "/openai/v1/responses",
            json!({"model": "m-json", "input": "hi"}),
        )
        .await;
    assert_eq!(status, 200);
    let event = w.log.wait_for(1).await.remove(0);
    w.wait_recorded(3).await;
    w.queue.submit(&event);
    w.queue.flush().await;
    assert_eq!(
        w.billing.recorded().await.len(),
        3,
        "a replay books nothing more"
    );
    assert_eq!(w.debits("replayed"), 1);
}

#[test]
fn the_unused_port_is_the_one_billing_offers() {
    fn takes(_: &dyn Billing) {}
    takes(&FakeBilling::new());
}
