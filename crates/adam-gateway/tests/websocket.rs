//! The WebSocket upstream transport (ADR-0058, amended 2026-12-02): a stub upstream that speaks the
//! Responses WebSocket mode, against the same stub's SSE side. The gateway must give the same answer, the
//! same compact stream and the same usage facts whichever transport answered; and a refused upgrade or a
//! close in the middle must fail with a clear class.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "common.rs"]
mod common;

use std::time::Duration;

use adam_gateway::provider::TransportMode;
use adam_gateway::usage::UsageEvent;
use adam_llm_stream::{Decoder, ErrorClass, Item};
use common::{Harness, Options, PROVIDER_KEY, WsMode, start};
use serde_json::{Value, json};

async fn harness(transport: TransportMode) -> Harness {
    start(Options {
        transport,
        ..Options::default()
    })
    .await
}

/// The facts of a usage event that do not depend on the clock or on the call's own id.
fn facts(event: &UsageEvent) -> Value {
    let mut value = serde_json::to_value(event).unwrap();
    for key in [
        "event_id",
        "occurred_at",
        "duration_ms",
        "first_token_ms",
        "trace",
    ] {
        value.as_object_mut().unwrap().remove(key);
    }
    value
}

async fn answer(harness: &Harness, accept: Option<&str>) -> (u16, Vec<u8>) {
    harness.stub.gate.notify_one();
    let mut call = harness.post(
        "/openai/v1/responses",
        &json!({"model": "m-stream", "input": "hi", "stream": true}),
    );
    if let Some(accept) = accept {
        call = call.header("accept", accept);
    }
    // A body that breaks before its first byte reached the caller is a failed send; that is a cut answer too.
    let Ok(response) = call.send().await else {
        return (0, Vec::new());
    };
    let status = response.status().as_u16();
    (
        status,
        response
            .bytes()
            .await
            .map(|b| b.to_vec())
            .unwrap_or_default(),
    )
}

#[tokio::test]
async fn the_sse_answer_the_compact_stream_and_the_usage_facts_are_the_same_over_both_transports() {
    let sse = harness(TransportMode::Sse).await;
    let ws = harness(TransportMode::Websocket).await;
    let (sse_status, sse_body) = answer(&sse, None).await;
    let (ws_status, ws_body) = answer(&ws, None).await;
    assert_eq!((sse_status, ws_status), (200, 200));
    assert!(String::from_utf8_lossy(&ws_body).contains("event: response.completed"));
    // The same events in the same order. (The stub's two sides write object keys in their own order, and
    // an upstream's key order is its own, so compare what each event says.)
    let events = |body: &[u8]| -> Vec<(String, Value)> {
        String::from_utf8_lossy(body)
            .split("\n\n")
            .filter(|block| !block.is_empty())
            .map(|block| {
                let name = block
                    .lines()
                    .next()
                    .unwrap()
                    .strip_prefix("event: ")
                    .unwrap();
                let data = block
                    .lines()
                    .nth(1)
                    .unwrap()
                    .strip_prefix("data: ")
                    .unwrap();
                (name.to_owned(), serde_json::from_str(data).unwrap())
            })
            .collect()
    };
    assert_eq!(events(&ws_body), events(&sse_body));
    assert_eq!(events(&ws_body).len(), 3);

    let compact = |body: Vec<u8>| {
        let mut decoder = Decoder::new();
        let items = decoder.push(&body).unwrap();
        assert!(decoder.finish().is_ok());
        items
    };
    let (_, sse_compact) = answer(&sse, Some("application/cbor-seq")).await;
    let (_, ws_compact) = answer(&ws, Some("application/cbor-seq")).await;
    let (sse_items, ws_items) = (compact(sse_compact), compact(ws_compact));
    assert_eq!(sse_items, ws_items);
    assert!(matches!(ws_items.last(), Some(Item::Trailer { .. })));
    assert!(
        ws_items
            .iter()
            .any(|i| matches!(i, Item::Text(t) if t == "the answer"))
    );

    let (sse_usage, ws_usage) = (sse.usage.wait_for(2).await, ws.usage.wait_for(2).await);
    assert_eq!(sse_usage.len(), 2);
    assert_eq!(ws_usage.len(), 2);
    for (a, b) in sse_usage.iter().zip(&ws_usage) {
        assert_eq!(facts(a), facts(b));
    }
    assert_eq!(ws_usage[0].prompt_tokens, 1000);
    assert_eq!(ws_usage[0].cached_tokens, 400);
    assert_eq!(ws_usage[0].reasoning_tokens, Some(120));
}

#[tokio::test]
async fn a_whole_json_answer_is_the_provider_response_object_over_both_transports() {
    let sse = harness(TransportMode::Sse).await;
    let ws = harness(TransportMode::Websocket).await;
    let mut bodies = Vec::new();
    for harness in [&sse, &ws] {
        let response = harness
            .post(
                "/openai/v1/responses",
                &json!({"model": "m-json", "input": "hi"}),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(response.headers()["content-type"], "application/json");
        bodies.push(response.json::<Value>().await.unwrap());
    }
    assert_eq!(bodies[0], bodies[1]);
    assert_eq!(
        facts(&ws.usage.wait_for(1).await[0]),
        facts(&sse.usage.wait_for(1).await[0])
    );
}

#[tokio::test]
async fn the_upstream_gets_a_response_create_event_and_the_provider_key_on_the_handshake() {
    let ws = harness(TransportMode::Websocket).await;
    let (status, _) = answer(&ws, None).await;
    assert_eq!(status, 200);
    let seen = ws.stub.seen.lock().await.clone();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].path, "/responses (ws)");
    assert_eq!(seen[0].body["type"], "response.create");
    assert_eq!(seen[0].body["model"], "stream-model");
    assert!(
        seen[0].body.get("stream").is_none(),
        "streaming is implicit in this mode"
    );
    assert!(seen[0].body.get("background").is_none());
    assert_eq!(
        seen[0].headers["authorization"],
        format!("Bearer {PROVIDER_KEY}")
    );
    // The caller's identity never goes upstream.
    assert!(!seen[0].headers.contains_key("x-account-id"));
}

#[tokio::test]
async fn a_provider_error_event_with_a_status_is_that_status_and_is_not_metered() {
    let ws = harness(TransportMode::Websocket).await;
    let response = ws
        .post(
            "/openai/v1/responses",
            &json!({"model": "m-fail", "input": "hi", "stream": true}),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 429);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["error"]["type"], "rate_limit");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(ws.usage.events().await.is_empty());
}

#[tokio::test]
async fn a_provider_error_event_after_the_first_frame_keeps_its_status_in_a_whole_answer() {
    let ws = harness(TransportMode::Websocket).await;
    let response = ws
        .post(
            "/openai/v1/responses",
            &json!({"model": "m-late-fail", "input": "hi"}),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 429);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["error"]["type"], "rate_limit");
}

#[tokio::test]
async fn a_refused_upgrade_fails_with_its_own_class_and_sends_nothing() {
    let ws = harness(TransportMode::Websocket).await;
    *ws.stub.ws_mode.lock().await = WsMode::Refuse(404);
    let response = ws
        .post(
            "/openai/v1/responses",
            &json!({"model": "m-stream", "input": "hi", "stream": true}),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 502);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["error"]["code"], "provider_upgrade_refused");
    // No silent switch to SSE: the stub saw no POST and no `response.create`.
    assert!(ws.stub.seen.lock().await.is_empty());
    assert!(ws.usage.events().await.is_empty());
}

#[tokio::test]
async fn websocket_then_sse_falls_back_only_when_the_upgrade_is_refused() {
    let gw = harness(TransportMode::WebsocketThenSse).await;
    *gw.stub.ws_mode.lock().await = WsMode::Refuse(426);
    let (status, body) = answer(&gw, None).await;
    assert_eq!(status, 200);
    assert!(String::from_utf8_lossy(&body).contains("event: response.completed"));
    let seen = gw.stub.seen.lock().await.clone();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].path, "/responses", "the SSE POST answered");
    assert_eq!(gw.usage.wait_for(1).await.len(), 1);
    drop(seen);
    // An upgrade that works is used, and a close in the middle is not retried over SSE.
    *gw.stub.ws_mode.lock().await = WsMode::CloseMidStream;
    let (_, cut) = answer(&gw, None).await;
    assert!(!String::from_utf8_lossy(&cut).contains("response.completed"));
    let seen = gw.stub.seen.lock().await.clone();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[1].path, "/responses (ws)");
}

#[tokio::test]
async fn a_close_in_the_middle_is_a_cut_answer_never_a_finished_one_and_is_not_metered() {
    let ws = harness(TransportMode::Websocket).await;
    *ws.stub.ws_mode.lock().await = WsMode::CloseMidStream;

    // The SSE answer breaks: the caller's read fails, it never sees `response.completed`.
    ws.stub.gate.notify_one();
    let sent = ws
        .post(
            "/openai/v1/responses",
            &json!({"model": "m-stream", "input": "hi", "stream": true}),
        )
        .send()
        .await;
    if let Ok(response) = sent {
        assert_eq!(response.status(), 200);
        assert!(response.bytes().await.is_err());
    }

    // The compact answer ends with an error item of class `closed`, and no trailer.
    ws.stub.gate.notify_one();
    let response = ws
        .post(
            "/openai/v1/responses",
            &json!({"model": "m-stream", "input": "hi"}),
        )
        .header("accept", "application/cbor-seq")
        .send()
        .await
        .unwrap();
    let mut decoder = Decoder::new();
    let items = decoder.push(&response.bytes().await.unwrap()).unwrap();
    assert!(!items.iter().any(|i| matches!(i, Item::Trailer { .. })));
    assert!(matches!(
        items.last(),
        Some(Item::Error {
            class: ErrorClass::Closed,
            ..
        })
    ));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(ws.usage.events().await.is_empty());
}

#[test]
fn an_https_base_url_builds_a_wss_adapter_with_explicit_tls() {
    use adam_gateway::provider::ModelProvider as _;
    let provider = adam_gateway::provider_ws::OpenAiWebSocket::new(
        "p".to_owned(),
        "https://api.openai.com/v1",
        vec![adam_gateway::wire::Wire::Responses],
        None,
        "openai".to_owned(),
        Duration::from_secs(1),
        None,
    )
    .unwrap();
    let target = provider.target();
    assert_eq!(
        (target.address.as_str(), target.port),
        ("api.openai.com", 443)
    );
}

#[tokio::test]
async fn the_metrics_and_the_span_name_the_transport_that_answered() {
    use adam_gateway::telemetry::Pipelines;
    use opentelemetry_sdk::logs::InMemoryLogExporter;
    use opentelemetry_sdk::metrics::InMemoryMetricExporter;
    use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData};
    use opentelemetry_sdk::trace::InMemorySpanExporter;

    let (spans, metrics) = (
        InMemorySpanExporter::default(),
        InMemoryMetricExporter::default(),
    );
    let pipelines = Pipelines::with_exporters(
        "test",
        spans.clone(),
        metrics.clone(),
        InMemoryLogExporter::default(),
    );
    let gw = start(Options {
        transport: TransportMode::WebsocketThenSse,
        pipelines: Some(pipelines),
        ..Options::default()
    })
    .await;
    // One call over the WebSocket, then one that falls back to SSE.
    let _ = answer(&gw, None).await;
    *gw.stub.ws_mode.lock().await = WsMode::Refuse(426);
    let _ = answer(&gw, None).await;
    gw.usage.wait_for(2).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    gw.pipelines.flush();

    let mut span_values: Vec<String> = spans
        .get_finished_spans()
        .unwrap()
        .iter()
        .flat_map(|s| s.attributes.iter())
        .filter(|kv| kv.key.as_str() == "another.llm.upstream.transport")
        .map(|kv| kv.value.to_string())
        .collect();
    span_values.sort();
    assert_eq!(span_values, ["sse", "websocket"]);

    let mut labelled = 0;
    let mut fallbacks = 0;
    for resource in metrics.get_finished_metrics().unwrap() {
        for scope in resource.scope_metrics() {
            for metric in scope.metrics() {
                if let AggregatedMetrics::F64(MetricData::Histogram(h)) = metric.data()
                    && metric.name() == "gen_ai.client.inference.duration"
                {
                    for point in h.data_points() {
                        labelled += point
                            .attributes()
                            .filter(|kv| kv.key.as_str() == "another.llm.upstream.transport")
                            .count();
                    }
                }
                if let AggregatedMetrics::U64(MetricData::Sum(s)) = metric.data()
                    && metric.name() == "llm_upstream_fallbacks_total"
                {
                    fallbacks += s.data_points().map(|p| p.value()).sum::<u64>();
                }
            }
        }
    }
    assert_eq!(labelled, 2, "one data point per transport");
    assert_eq!(fallbacks, 1);
}

/// Per-stream memory and first-token time of the two upstream transports, against the stub, with `N` compact
/// streams held open at once (the stub waits after its first event). Run by hand, in release:
/// `ulimit -n 20000; TRANSPORT=websocket N=200 cargo test --release -p adam-gateway --test websocket -- --ignored --nocapture measure`.
/// The gateway and the stub share one process, so the figure is the pair; the difference between the
/// transports is what the number is for.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "a measurement, run by hand"]
async fn measure_memory_and_first_token_per_stream() {
    fn rss_kb() -> u64 {
        let out = std::process::Command::new("ps")
            .args(["-o", "rss=", "-p", &std::process::id().to_string()])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout)
            .trim()
            .parse()
            .unwrap_or(0)
    }
    let n: usize = std::env::var("N")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(500);
    // One transport per process (`TRANSPORT=sse|websocket`): a second run in the same process would reuse
    // the memory the first one freed and flatter itself.
    let only = std::env::var("TRANSPORT").unwrap_or_default();
    for transport in [TransportMode::Sse, TransportMode::Websocket] {
        let name = if transport == TransportMode::Sse {
            "sse"
        } else {
            "websocket"
        };
        if !only.is_empty() && only != name {
            continue;
        }
        let gw = std::sync::Arc::new(harness(transport).await);
        // Warm up: one whole call, so lazy allocations are not counted per stream.
        gw.stub.gate.notify_one();
        let _ = gw
            .post(
                "/openai/v1/responses",
                &json!({"model": "m-stream", "input": "hi"}),
            )
            .header("accept", "application/cbor-seq")
            .send()
            .await
            .unwrap()
            .bytes()
            .await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        let before = rss_kb();
        let release = std::sync::Arc::new(tokio::sync::Notify::new());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut tasks = Vec::new();
        for _ in 0..n {
            let (gw, release, tx) = (gw.clone(), release.clone(), tx.clone());
            tasks.push(tokio::spawn(async move {
                let start = std::time::Instant::now();
                let mut response = gw
                    .post(
                        "/openai/v1/responses",
                        &json!({"model": "m-stream", "input": "hi"}),
                    )
                    .header("accept", "application/cbor-seq")
                    .send()
                    .await
                    .unwrap();
                let _ = response.chunk().await.unwrap();
                tx.send(start.elapsed()).unwrap();
                release.notified().await;
                while response.chunk().await.ok().flatten().is_some() {}
            }));
        }
        let mut firsts = Vec::new();
        while firsts.len() < n {
            firsts.push(rx.recv().await.unwrap());
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        let held = rss_kb();
        firsts.sort();
        println!(
            "{transport:?}: {n} streams open, first item p50 {:?} p99 {:?}, rss {} KB -> {} KB, {} KB per stream (gateway + stub + {n} test clients in one process)",
            firsts[n / 2],
            firsts[n * 99 / 100],
            before,
            held,
            held.saturating_sub(before) / n as u64
        );
        // Open the gate for every stream, then let them finish.
        for _ in 0..n {
            gw.stub.gate.notify_one();
        }
        release.notify_waiters();
        for task in tasks {
            let _ = task.await;
        }
    }
}
