//! The debit outbox (ADR-AG-0003): a debit that leaves the queue without `recorded` or `replayed` waits in the gateway's
//! Redis and is sent again from there. A full queue, a refusal a new price fixes, a stop with a full queue, two replicas
//! and one entry, expiry, Redis down, and the account purge. The Redis cases use `ANOTHER_TEST_REDIS_URL` (and
//! `ANOTHER_TEST_REDIS_CLUSTER_URL`); without a server they are skipped, and fail when `ANOTHER_TEST_REQUIRE_REDIS` is set.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "common.rs"]
mod common;

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use adam_billing::{Billing, Call, ErrorClass, FakeBilling};
use adam_gateway::debit::{Batch, DebitQueue, DebitSettings, DebitingSink};
use adam_gateway::debit_outbox::{
    CLAIM, Entry, FIRST_REFUSAL_WAIT, MemoryOutbox, Outbox, OutboxSettings, OutboxStore, Pass,
    REFUSAL_WAIT, Reason, RedisOutbox, Resender,
};
use adam_gateway::redis_store::RedisStore;
use adam_gateway::telemetry::{Pipelines, Telemetry};
use adam_gateway::testkit::MemoryUsageSink;
use adam_gateway::usage::UsageEvent;
use chrono::{DateTime, Utc};
use common::{Options, start};
use opentelemetry_sdk::logs::InMemoryLogExporter;
use opentelemetry_sdk::metrics::InMemoryMetricExporter;
use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData};
use opentelemetry_sdk::trace::InMemorySpanExporter;
use serde_json::json;

fn fast() -> DebitSettings {
    DebitSettings {
        initial_backoff: Duration::from_millis(20),
        max_backoff: Duration::from_millis(40),
        flush_timeout: Duration::from_millis(200),
        ..DebitSettings::default()
    }
}

fn pipelines() -> (Pipelines, InMemoryMetricExporter) {
    let metrics = InMemoryMetricExporter::default();
    let pipelines = Pipelines::with_exporters(
        "test",
        InMemorySpanExporter::default(),
        metrics.clone(),
        InMemoryLogExporter::default(),
    );
    (pipelines, metrics)
}

/// The last value of `name` for the attribute `key=value`: a counter's sum or a gauge's level.
fn metric(
    pipelines: &Pipelines,
    exporter: &InMemoryMetricExporter,
    name: &str,
    key: &str,
    value: &str,
) -> u64 {
    pipelines.flush();
    let mut found = 0;
    for resource in exporter.get_finished_metrics().unwrap() {
        for scope in resource.scope_metrics() {
            for m in scope.metrics() {
                if m.name() != name {
                    continue;
                }
                let matches = |kv: &opentelemetry::KeyValue| {
                    kv.key.as_str() == key && kv.value.as_str() == value
                };
                match m.data() {
                    AggregatedMetrics::U64(MetricData::Sum(sum)) => {
                        for point in sum.data_points() {
                            if point.attributes().any(matches) {
                                found = found.max(point.value());
                            }
                        }
                    }
                    AggregatedMetrics::U64(MetricData::Gauge(gauge)) => {
                        for point in gauge.data_points() {
                            if point.attributes().any(matches) {
                                found = point.value();
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    found
}

/// A queue, its outbox in memory and a resender, without the HTTP surface.
struct World {
    billing: Arc<FakeBilling>,
    store: Arc<MemoryOutbox>,
    queue: DebitQueue,
    resender: Resender,
    pipelines: Pipelines,
    metrics: InMemoryMetricExporter,
}

impl World {
    fn new(settings: DebitSettings) -> Self {
        let (pipelines, metrics) = pipelines();
        let billing = Arc::new(FakeBilling::new());
        let store = Arc::new(MemoryOutbox::new());
        let outbox = Outbox::new(store.clone(), OutboxSettings::default());
        let queue = DebitQueue::spawn_with_outbox(
            billing.clone(),
            settings,
            pipelines.telemetry(),
            Some(outbox.clone()),
        );
        let resender = Resender::new(outbox, billing.clone(), pipelines.telemetry(), settings);
        Self {
            billing,
            store,
            queue,
            resender,
            pipelines,
            metrics,
        }
    }

    fn debits(&self, outcome: &str) -> u64 {
        metric(
            &self.pipelines,
            &self.metrics,
            "llm_debit_total",
            "outcome",
            outcome,
        )
    }

    fn waiting(&self, reason: &str) -> u64 {
        metric(
            &self.pipelines,
            &self.metrics,
            "llm_debit_outbox",
            "reason",
            reason,
        )
    }

    async fn wait_entries(&self, count: usize) -> Vec<Entry> {
        for _ in 0..300 {
            let entries = self.store.entries().await;
            if entries.len() >= count {
                return entries;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        self.store.entries().await
    }

    async fn record_calls(&self) -> usize {
        self.billing
            .calls()
            .await
            .iter()
            .filter(|c| matches!(c, Call::RecordUsage(..)))
            .count()
    }
}

fn event(id: &str, account: &str) -> UsageEvent {
    UsageEvent {
        billing: adam_gateway::catalogue::Billing::Priced,
        account_id: account.into(),
        model: "m-json".into(),
        azp: None,
        thread_id: None,
        message_id: None,
        project: None,
        event_id: id.into(),
        occurred_at: chrono::Utc::now(),
        operation: "responses",
        provider: "p".into(),
        duration_ms: 1,
        first_token_ms: None,
        prompt_tokens: 1000,
        completion_tokens: 500,
        total_tokens: 1500,
        cached_tokens: 400,
        cache_write_tokens: 0,
        reasoning_tokens: None,
        trace: None,
        audio_ms: None,
        billed_seconds: None,
        upstream_audio_ms: None,
        segments: None,
        first_partial_ms: None,
        input_chars: None,
        audio_bytes: None,
        voice: None,
    }
}

fn batch(id: &str, account: &str) -> Batch {
    Batch::of(&event(id, account), Utc::now()).unwrap()
}

fn later(now: DateTime<Utc>, by: Duration) -> DateTime<Utc> {
    now + chrono::Duration::from_std(by).unwrap()
}

#[tokio::test]
async fn a_full_queue_spills_to_the_outbox_and_the_resender_sends_it_when_treasury_is_back() {
    let (pipelines, metrics) = pipelines();
    let telemetry = pipelines.telemetry();
    let billing = Arc::new(FakeBilling::new());
    let store = Arc::new(MemoryOutbox::new());
    let outbox = Outbox::new(store.clone(), OutboxSettings::default());
    let settings = DebitSettings {
        queue_capacity: 1,
        concurrency: 1,
        ..fast()
    };
    let queue = DebitQueue::spawn_with_outbox(
        billing.clone(),
        settings,
        telemetry.clone(),
        Some(outbox.clone()),
    );
    let log = Arc::new(MemoryUsageSink::default());
    let harness = start(Options {
        usage: Some(Arc::new(DebitingSink::new(log.clone(), queue.clone()))),
        pipelines: Some(pipelines),
        ..Options::default()
    })
    .await;
    billing.down.store(true, Ordering::SeqCst);
    let started = Instant::now();
    for _ in 0..5 {
        let response = harness
            .post(
                "/openai/v1/responses",
                &json!({"model": "m-json", "input": "hi"}),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 200);
        let _ = response.bytes().await;
    }
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "the answers did not wait for the outbox"
    );
    log.wait_for(5).await;
    // One is being sent, one waits; the other three went to the outbox, due at once, and none was lost.
    let mut spilled = Vec::new();
    for _ in 0..300 {
        spilled = store.entries().await;
        if spilled.len() >= 3 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(spilled.len() >= 3, "{spilled:?}");
    assert!(spilled.iter().all(|e| e.reason == Reason::Dropped));
    let one = &spilled[0];
    assert_eq!(one.batch.owner, "acc_test");
    assert_eq!(one.batch.model, "m-json");
    assert_eq!(one.batch.meters.len(), 3);
    let held = serde_json::to_string(one).unwrap();
    assert!(
        !held.contains("hi") && !held.contains("price"),
        "no prompt, no price: {held}"
    );
    let metric = |outcome: &str| {
        metric(
            &harness.pipelines,
            &metrics,
            "llm_debit_total",
            "outcome",
            outcome,
        )
    };
    assert!(metric("spilled") >= 3);
    assert_eq!(metric("dropped"), 0, "nothing was given up");

    // adam-treasury is back: the queue drains, and the resender sends what the outbox holds.
    billing.down.store(false, Ordering::SeqCst);
    for _ in 0..300 {
        if queue.pending() == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let resender = Resender::new(outbox, billing.clone(), telemetry, settings);
    let pass = resender.pass(Utc::now()).await;
    assert_eq!(pass.recorded, spilled.len());
    assert!(store.entries().await.is_empty());
    assert_eq!(
        billing.recorded().await.len(),
        15,
        "five calls, three meters each"
    );
    let usage = log.events().await;
    for entry in &spilled {
        assert!(usage.iter().any(|u| u.event_id == entry.batch.event_id));
    }
}

#[tokio::test]
async fn a_refusal_waits_in_the_outbox_and_a_new_price_lets_it_through() {
    let w = World::new(fast());
    *w.billing.rejection.lock().await = Some((ErrorClass::Invalid, "unpriced_model".to_owned()));
    let now = Utc::now();
    w.queue.submit(&event("e-refused", "acc_a"));
    let entries = w.wait_entries(1).await;
    assert_eq!(entries.len(), 1);
    let entry = &entries[0];
    assert_eq!(entry.reason, Reason::Refused);
    assert_eq!(entry.rule.as_deref(), Some("unpriced_model"));
    assert_eq!(entry.refusals, 1);
    assert_eq!(w.debits("refused"), 1);
    assert_eq!(w.debits("spilled"), 1);
    assert_eq!(w.record_calls().await, 1, "the queue sent it once");

    // Not due for an hour.
    assert_eq!(w.resender.pass(now).await, Pass::default());
    assert_eq!(w.record_calls().await, 1);
    // An hour later it is tried, refused again, and waits six hours, its rule kept.
    let first = later(now, FIRST_REFUSAL_WAIT + Duration::from_secs(5));
    assert_eq!(w.resender.pass(first).await.refused, 1);
    assert_eq!(w.record_calls().await, 2);
    let entry = w.store.entries().await.remove(0);
    assert_eq!(
        (entry.refusals, entry.rule.as_deref()),
        (2, Some("unpriced_model"))
    );
    let due = w
        .store
        .due_at(Reason::Refused, "e-refused")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(due, later(first, REFUSAL_WAIT).timestamp_millis());
    assert_eq!(
        w.resender
            .pass(later(first, Duration::from_secs(3600)))
            .await,
        Pass::default()
    );

    // The price is added: the next attempt goes through, with the call's own event ids and time.
    *w.billing.rejection.lock().await = None;
    let second = later(first, REFUSAL_WAIT + Duration::from_secs(1));
    assert_eq!(w.resender.pass(second).await.recorded, 1);
    assert!(w.store.entries().await.is_empty());
    let recorded = w.billing.recorded().await;
    let mut ids: Vec<&str> = recorded.iter().map(|e| e.event_id.as_str()).collect();
    ids.sort_unstable();
    assert_eq!(
        ids,
        ["e-refused:cached", "e-refused:input", "e-refused:output"]
    );
    assert!(
        recorded
            .iter()
            .all(|e| e.occurred_at == entry.batch.occurred_at)
    );
    assert_eq!(w.debits("refused"), 2);
    assert_eq!(w.debits("recorded"), 1);
}

/// The id is a 26-character ULID text since 2026-12-07, and was a 36-character UUID v4 text before: an entry of either waits in
/// the outbox and is sent again with its meter suffixes, as it was.
#[tokio::test]
async fn an_entry_of_a_uuid_v4_id_and_one_of_a_ulid_id_wait_and_are_sent_again() {
    let v4 = "9b2f1c64-7d3e-4a58-8f0b-3c6d5e1a7b92";
    let ulid = "01FWHE4YDGFK1SHH6W1G60EECF";
    assert_eq!((v4.len(), ulid.len()), (36, 26));
    assert!(adam_gateway::debit_outbox::valid_event_id(v4));
    assert!(adam_gateway::debit_outbox::valid_event_id(ulid));
    let w = World::new(fast());
    *w.billing.rejection.lock().await = Some((ErrorClass::Invalid, "unpriced_model".to_owned()));
    w.queue.submit(&event(v4, "acc_a"));
    w.queue.submit(&event(ulid, "acc_a"));
    let entries = w.wait_entries(2).await;
    let mut kept: Vec<&str> = entries.iter().map(|e| e.batch.event_id.as_str()).collect();
    kept.sort_unstable();
    assert_eq!(kept, [ulid, v4]);
    for id in [v4, ulid] {
        assert!(w.store.get(id).await.unwrap().is_some(), "{id}");
        assert!(
            w.store.due_at(Reason::Refused, id).await.unwrap().is_some(),
            "{id}"
        );
    }
    *w.billing.rejection.lock().await = None;
    let at = later(
        Utc::now(),
        FIRST_REFUSAL_WAIT + REFUSAL_WAIT + Duration::from_secs(1),
    );
    assert_eq!(w.resender.pass(at).await.recorded, 2);
    assert!(w.store.entries().await.is_empty());
    let recorded = w.billing.recorded().await;
    let mut ids: Vec<&str> = recorded.iter().map(|e| e.event_id.as_str()).collect();
    ids.sort_unstable();
    let mut want = Vec::new();
    for id in [ulid, v4] {
        for suffix in ["cached", "input", "output"] {
            want.push(format!("{id}:{suffix}"));
        }
    }
    assert_eq!(ids, want);
}

#[tokio::test]
async fn a_stop_with_a_full_queue_moves_what_is_left_to_the_outbox() {
    let w = World::new(DebitSettings {
        queue_capacity: 3,
        concurrency: 1,
        ..fast()
    });
    w.billing.down.store(true, Ordering::SeqCst);
    // The first is taken by the worker before the next ones fill the queue.
    w.queue.submit(&event("s0", "acc_a"));
    for _ in 0..100 {
        if w.record_calls().await > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    for id in ["s1", "s2", "s3", "s4"] {
        w.queue.submit(&event(id, "acc_a"));
    }
    // One sending, three queued, one dropped into the outbox.
    assert_eq!(w.wait_entries(1).await.len(), 1);
    assert_eq!(w.queue.pending(), 4);

    w.queue.flush().await;
    assert_eq!(w.queue.pending(), 0);
    let entries = w.wait_entries(5).await;
    let reasons: Vec<(&str, Reason)> = entries
        .iter()
        .map(|e| (e.batch.event_id.as_str(), e.reason))
        .collect();
    assert_eq!(reasons.len(), 5, "{reasons:?}");
    assert_eq!(
        reasons
            .iter()
            .filter(|(_, r)| *r == Reason::Stopped)
            .count(),
        4,
        "{reasons:?}"
    );
    assert_eq!(
        reasons
            .iter()
            .filter(|(_, r)| *r == Reason::Dropped)
            .count(),
        1
    );
    assert_eq!(w.debits("dropped"), 0);
    assert_eq!(w.debits("spilled"), 5);
    // After the stop, a late debit goes straight to the outbox.
    w.queue.submit(&event("s5", "acc_a"));
    assert_eq!(w.wait_entries(6).await.len(), 6);
    w.resender.count().await;
    assert_eq!(w.waiting("stopped"), 5);
    assert_eq!(w.waiting("dropped"), 1);
    assert_eq!(w.waiting("refused"), 0);

    // Another replica (or this one, restarted) sends them.
    w.billing.down.store(false, Ordering::SeqCst);
    assert_eq!(w.resender.pass(Utc::now()).await.recorded, 6);
    assert!(w.store.entries().await.is_empty());
    w.resender.count().await;
    assert_eq!(w.waiting("stopped"), 0);
}

async fn two_replicas_send_one_entry_once(store: Arc<dyn OutboxStore>, owner: &str) {
    let (pipelines, _metrics) = pipelines();
    let billing = Arc::new(FakeBilling::new());
    let outbox = Outbox::new(store.clone(), OutboxSettings::default());
    let now = Utc::now();
    let ids: Vec<String> = (0..20).map(|i| format!("{owner}-e{i}")).collect();
    for id in &ids {
        let entry = Entry::new(batch(id, owner), Reason::Dropped, None, now);
        store
            .put(&entry, None, now, Duration::from_secs(600))
            .await
            .unwrap();
    }
    // A claim is held by one replica at a time.
    assert!(store.claim(&ids[0], CLAIM).await.unwrap());
    assert!(!store.claim(&ids[0], CLAIM).await.unwrap());
    store.release(&ids[0]).await.unwrap();

    let replicas: Vec<Resender> = (0..4)
        .map(|_| {
            Resender::new(
                outbox.clone(),
                billing.clone(),
                pipelines.telemetry(),
                fast(),
            )
        })
        .collect();
    let passes = futures_util::future::join_all(
        replicas
            .iter()
            .map(|r| r.pass(later(now, Duration::from_secs(1)))),
    )
    .await;
    let recorded: usize = passes.iter().map(|p| p.recorded).sum();
    assert_eq!(recorded, 20, "{passes:?}");
    let sends = billing
        .calls()
        .await
        .iter()
        .filter(|c| matches!(c, Call::RecordUsage(..)))
        .count();
    assert_eq!(sends, 20, "each entry was sent once");
    for id in &ids {
        assert!(store.get(id).await.unwrap().is_none());
    }
}

#[tokio::test]
async fn two_replicas_and_one_entry_in_memory() {
    two_replicas_send_one_entry_once(Arc::new(MemoryOutbox::new()), "acc_m").await;
}

#[tokio::test]
async fn an_entry_past_park_days_is_given_up_counted_and_never_sent() {
    let w = World::new(fast());
    let now = Utc::now();
    let old = Entry::new(
        batch("e-old", "acc_a"),
        Reason::Dropped,
        None,
        later(now, Duration::ZERO) - chrono::Duration::days(8),
    );
    w.store
        .put(&old, None, now, Duration::from_secs(600))
        .await
        .unwrap();
    assert_eq!(w.resender.pass(now).await.expired, 1);
    assert_eq!(w.record_calls().await, 0, "an expired debit is not sent");
    assert!(w.store.entries().await.is_empty());
    assert_eq!(w.debits("expired"), 1);

    // A refusal near the end waits until the end, not six hours past it, and is then given up.
    *w.billing.rejection.lock().await = Some((ErrorClass::Invalid, "unpriced_model".to_owned()));
    let mut late = Entry::new(
        batch("e-late", "acc_a"),
        Reason::Refused,
        Some("unpriced_model".to_owned()),
        now - chrono::Duration::days(7) + chrono::Duration::minutes(30),
    );
    late.refusals = 3;
    w.store
        .put(&late, None, now, Duration::from_secs(600))
        .await
        .unwrap();
    assert_eq!(w.resender.pass(now).await.refused, 1);
    let ends = late.spilled_at + chrono::Duration::days(7);
    assert_eq!(
        w.store.due_at(Reason::Refused, "e-late").await.unwrap(),
        Some(ends.timestamp_millis())
    );
    assert_eq!(w.resender.pass(ends).await.expired, 1);
    assert!(w.store.entries().await.is_empty());
    assert_eq!(w.debits("expired"), 2);
}

#[tokio::test]
async fn redis_down_drops_as_before_and_never_blocks_the_answer() {
    let (pipelines, metrics) = pipelines();
    let telemetry: Telemetry = pipelines.telemetry();
    let billing = Arc::new(FakeBilling::new());
    let store = Arc::new(MemoryOutbox::new());
    store.down.store(true, Ordering::SeqCst);
    let outbox = Outbox::new(store.clone(), OutboxSettings::default());
    let settings = DebitSettings {
        queue_capacity: 1,
        concurrency: 1,
        ..fast()
    };
    let queue = DebitQueue::spawn_with_outbox(
        billing.clone(),
        settings,
        telemetry.clone(),
        Some(outbox.clone()),
    );
    let log = Arc::new(MemoryUsageSink::default());
    let harness = start(Options {
        usage: Some(Arc::new(DebitingSink::new(log.clone(), queue.clone()))),
        pipelines: Some(pipelines),
        ..Options::default()
    })
    .await;
    billing.down.store(true, Ordering::SeqCst);
    let started = Instant::now();
    for _ in 0..5 {
        let response = harness
            .post(
                "/openai/v1/responses",
                &json!({"model": "m-json", "input": "hi"}),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 200);
        let _ = response.bytes().await;
    }
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(
        log.wait_for(5).await.len(),
        5,
        "the usage log keeps every event"
    );
    let count = |outcome: &str| {
        metric(
            &harness.pipelines,
            &metrics,
            "llm_debit_total",
            "outcome",
            outcome,
        )
    };
    for _ in 0..300 {
        if count("dropped") >= 3 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(count("dropped") >= 3, "dropped {}", count("dropped"));
    assert_eq!(count("spilled"), 0);

    // A refusal with Redis down is refused, counted and not kept, as before.
    billing.down.store(false, Ordering::SeqCst);
    *billing.rejection.lock().await = Some((ErrorClass::Invalid, "unpriced_model".to_owned()));
    queue.flush().await;
    let refused = DebitQueue::spawn_with_outbox(
        billing.clone(),
        fast(),
        telemetry.clone(),
        Some(outbox.clone()),
    );
    refused.submit(&event("e-down", "acc_a"));
    refused.flush().await;
    assert!(count("refused") >= 1);
    assert_eq!(count("spilled"), 0);

    // The resender asks again later and does not fail.
    let resender = Resender::new(outbox, billing.clone(), telemetry, settings);
    assert_eq!(resender.pass(Utc::now()).await, Pass::default());
    resender.count().await;
}

#[tokio::test]
async fn the_purge_deletes_an_accounts_debits_and_no_other() {
    purge_suite(Arc::new(MemoryOutbox::new())).await;
}

async fn purge_suite(store: Arc<dyn OutboxStore>) {
    let now = Utc::now();
    for (id, account) in [
        ("p1", "acc_p"),
        ("p2", "acc_p"),
        ("q1", "acc_p:q"),
        ("r1", "acc_r"),
    ] {
        let entry = Entry::new(batch(id, account), Reason::Dropped, None, now);
        store
            .put(&entry, None, now, Duration::from_secs(600))
            .await
            .unwrap();
    }
    assert_eq!(store.purge_account("acc_p").await.unwrap(), 2);
    assert!(store.get("p1").await.unwrap().is_none());
    assert!(store.get("q1").await.unwrap().is_some());
    assert!(store.due_at(Reason::Dropped, "p1").await.unwrap().is_none());
    assert_eq!(store.purge_account("acc_p").await.unwrap(), 0);
    assert_eq!(store.purge_account("acc_p:q").await.unwrap(), 1);
    assert_eq!(store.purge_account("acc_r").await.unwrap(), 1);
    let waiting: u64 = store.waiting().await.unwrap().iter().map(|(_, n)| n).sum();
    assert_eq!(waiting, 0);
}

#[test]
fn the_billing_port_is_the_one_the_resender_takes() {
    fn takes(_: Arc<dyn Billing>) {}
    takes(Arc::new(FakeBilling::new()));
}

// ---- Redis ----

fn url() -> String {
    std::env::var("ANOTHER_TEST_REDIS_URL").unwrap_or_else(|_| "redis://127.0.0.1:6379/".to_owned())
}

/// A prefix of its own, so a run never meets another's keys. The counter keeps two tests of one process apart even when
/// they read the clock at the same instant.
fn prefix() -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    format!(
        "gwtest-debits-{}-{}-{}:",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    )
}

async fn connect(url: &str, cluster: bool) -> Option<RedisStore> {
    match RedisStore::connect(url, "unused:", Duration::from_millis(500), None, cluster).await {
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

async fn redis_suite(redis: RedisStore) {
    let prefix = prefix();
    let outbox = RedisOutbox::new(redis.clone(), prefix.clone());
    assert_eq!(outbox.entry_key("e1"), format!("{prefix}e1"));
    assert_eq!(outbox.due_key(), format!("{prefix}due"));
    let now = Utc::now();

    // An entry, its TTL past parkDays, its member and its due time.
    let entry = Entry::new(
        batch("e1", "acc_a"),
        Reason::Refused,
        Some("unpriced_model".to_owned()),
        now,
    );
    let due = entry.first_due(now);
    outbox
        .put(&entry, None, due, Duration::from_secs(8 * 86_400))
        .await
        .unwrap();
    assert_eq!(outbox.get("e1").await.unwrap().unwrap(), entry);
    let ttl = outbox.ttl(&outbox.entry_key("e1")).await.unwrap();
    assert!(ttl > 7 * 86_400 && ttl <= 8 * 86_400, "{ttl}");
    assert_eq!(
        outbox.due_at(Reason::Refused, "e1").await.unwrap(),
        Some(due.timestamp_millis())
    );
    assert!(outbox.due(now, 10).await.unwrap().is_empty());
    assert_eq!(
        outbox.due(due, 10).await.unwrap(),
        [(Reason::Refused, "e1".to_owned())]
    );
    // A new reason moves the member.
    let mut moved = entry.clone();
    moved.reason = Reason::Stopped;
    outbox
        .put(&moved, Some(Reason::Refused), now, Duration::from_secs(600))
        .await
        .unwrap();
    assert!(
        outbox
            .due_at(Reason::Refused, "e1")
            .await
            .unwrap()
            .is_none()
    );
    let counts = outbox.waiting().await.unwrap();
    assert!(counts.contains(&(Reason::Stopped, 1)) && counts.contains(&(Reason::Refused, 0)));
    // A claim, once, until released.
    assert!(outbox.claim("e1", CLAIM).await.unwrap());
    assert!(!outbox.claim("e1", CLAIM).await.unwrap());
    outbox.release("e1").await.unwrap();
    assert!(outbox.claim("e1", Duration::from_millis(50)).await.unwrap());
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert!(
        outbox.claim("e1", CLAIM).await.unwrap(),
        "an old claim expires"
    );
    outbox.release("e1").await.unwrap();
    outbox.remove(Reason::Stopped, "e1").await.unwrap();
    assert!(outbox.get("e1").await.unwrap().is_none());
    // An event id that could misread a key is never written.
    let bad = Entry::new(
        Batch {
            event_id: "due".to_owned(),
            ..batch("x", "acc_a")
        },
        Reason::Dropped,
        None,
        now,
    );
    assert!(outbox.put(&bad, None, now, CLAIM).await.is_err());

    two_replicas_send_one_entry_once(
        Arc::new(RedisOutbox::new(redis.clone(), format!("{prefix}r:"))),
        "acc_r",
    )
    .await;
    purge_suite(Arc::new(RedisOutbox::new(redis, format!("{prefix}p:")))).await;
}

#[tokio::test]
async fn the_redis_outbox_keeps_its_keys_claims_and_purge() {
    if let Some(redis) = connect(&url(), false).await {
        redis_suite(redis).await;
    }
}

#[tokio::test]
async fn the_redis_outbox_works_on_a_cluster() {
    let Ok(url) = std::env::var("ANOTHER_TEST_REDIS_CLUSTER_URL") else {
        assert!(
            std::env::var("ANOTHER_TEST_REQUIRE_REDIS").is_err(),
            "ANOTHER_TEST_REQUIRE_REDIS is set and ANOTHER_TEST_REDIS_CLUSTER_URL is not"
        );
        eprintln!("skipped: no ANOTHER_TEST_REDIS_CLUSTER_URL");
        return;
    };
    if let Some(redis) = connect(&url, true).await {
        redis_suite(redis).await;
    }
}

#[test]
fn a_debit_that_waits_keeps_its_project_and_one_from_before_projects_still_reads() {
    let mut usage = event("e1", "acc_owner");
    usage.project = Some(adam_gateway::usage::ProjectUse {
        project_id: "00000000-0000-4000-8000-000000000001".into(),
        member_id: "acc_member".into(),
        currency: "EXA".into(),
    });
    let batch = Batch::of(&usage, Utc::now()).unwrap();
    let kept: Batch = serde_json::from_str(&serde_json::to_string(&batch).unwrap()).unwrap();
    assert_eq!(kept, batch);
    for sent in kept.usage() {
        assert_eq!(
            (sent.owner.as_str(), sent.member.as_str()),
            ("acc_owner", "acc_member")
        );
        assert_eq!(
            sent.budget.unwrap().budget,
            "00000000-0000-4000-8000-000000000001"
        );
    }
    // A call outside a project is written as before, so a replica of the version before reads it.
    let plain = serde_json::to_value(self::batch("e2", "acc_a")).unwrap();
    assert!(plain.get("budget").is_none(), "{plain}");
    let old: Batch = serde_json::from_value(plain).unwrap();
    assert_eq!(old.budget, None);
}
