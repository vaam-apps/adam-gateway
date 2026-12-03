//! The compact answer stream (ADR-0058, amended 2026-11-30): the provider's Responses events become the
//! items of `application/cbor-seq`. The flush rule is checked on a **paused clock**, to the millisecond:
//! the first token at once, then a flush at least every 50 ms, a count never flushing alone. The same
//! answer is then read over a real socket, as SSE and as the compact stream.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "common.rs"]
mod common;

use std::time::Duration;

use adam_gateway::compact::compact;
use adam_gateway::provider::{ProviderError, sse_chunks};
use adam_gateway::telemetry::Pipelines;
use adam_llm_stream::{Decoder, ErrorClass, Item, Stop};
use bytes::Bytes;
use common::{Options, start};
use futures_util::StreamExt as _;
use futures_util::stream::BoxStream;
use opentelemetry_sdk::metrics::InMemoryMetricExporter;
use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData};
use serde_json::{Value, json};
use tokio::time::Instant;

fn sse(event: &Value) -> Bytes {
    let kind = event["type"].as_str().unwrap();
    Bytes::from(format!("event: {kind}\ndata: {event}\n\n"))
}

fn created() -> Value {
    json!({"type": "response.created", "response": {"id": "resp_1", "created_at": 1_790_000_000, "status": "in_progress"}})
}

fn delta(text: &str) -> Value {
    json!({"type": "response.output_text.delta", "delta": text})
}

fn completed() -> Value {
    json!({"type": "response.completed", "response": {"id": "resp_1", "status": "completed",
        "usage": {"input_tokens": 12, "output_tokens": 7, "input_tokens_details": {"cached_tokens": 4},
        "output_tokens_details": {"reasoning_tokens": 2}}}})
}

/// One scripted event: it arrives `at` milliseconds after the start.
type Step = (u64, Result<Bytes, ProviderError>);

/// The SSE adapter's step: raw bytes become the gateway's chunks.
fn chunks(
    bytes: impl futures_util::Stream<Item = Result<Bytes, ProviderError>> + Send + Unpin + 'static,
) -> BoxStream<'static, Result<adam_gateway::event::Chunk, ProviderError>> {
    sse_chunks(bytes).boxed()
}

fn script(
    steps: Vec<Step>,
) -> impl futures_util::Stream<Item = Result<Bytes, ProviderError>> + Unpin {
    let start = Instant::now();
    Box::pin(futures_util::stream::unfold(
        (steps.into_iter(), start),
        |(mut steps, start)| async move {
            let (at, item) = steps.next()?;
            tokio::time::sleep_until(start + Duration::from_millis(at)).await;
            Some((item, (steps, start)))
        },
    ))
}

/// Every write of the answer: when it happened (ms from the start) and the items it held.
async fn writes(steps: Vec<Step>, telemetry: &Pipelines) -> Vec<(u64, Vec<Item>)> {
    let start = Instant::now();
    let mut body = compact(
        chunks(script(steps)),
        "m-stream".to_owned(),
        telemetry.telemetry(),
    );
    let mut decoder = Decoder::new();
    let mut out = Vec::new();
    while let Some(chunk) = body.next().await {
        let at = u64::try_from(start.elapsed().as_millis()).unwrap();
        out.push((at, decoder.push(&chunk.unwrap()).unwrap()));
    }
    assert!(
        decoder.finish().is_ok(),
        "the stream closed with a trailer or an error"
    );
    out
}

fn texts(items: &[Item]) -> Vec<&str> {
    items
        .iter()
        .filter_map(|i| {
            if let Item::Text(t) = i {
                Some(t.as_str())
            } else {
                None
            }
        })
        .collect()
}

fn ok(event: &Value) -> Result<Bytes, ProviderError> {
    Ok(sse(event))
}

fn gauge_and_late(exporter: &InMemoryMetricExporter, pipelines: &Pipelines) -> (i64, u64) {
    pipelines.flush();
    let (mut active, mut late) = (0, 0);
    for resource in exporter.get_finished_metrics().unwrap() {
        for scope in resource.scope_metrics() {
            for metric in scope.metrics() {
                match (metric.name(), metric.data()) {
                    ("llm_streams_active", AggregatedMetrics::I64(MetricData::Sum(sum))) => {
                        active = sum.data_points().map(|p| p.value()).sum();
                    }
                    ("llm_flush_late_total", AggregatedMetrics::U64(MetricData::Sum(sum))) => {
                        late = sum.data_points().map(|p| p.value()).sum();
                    }
                    _ => {}
                }
            }
        }
    }
    (active, late)
}

#[tokio::test(start_paused = true)]
async fn a_llamacpp_completion_has_no_reasoning_count_and_the_trailer_leaves_it_out() {
    // llama.cpp sends no `output_tokens_details`: the reasoning count is unknown, not zero.
    let done = json!({"type": "response.completed", "response": {"id": "resp_1", "status": "completed",
        "usage": {"input_tokens": 18, "output_tokens": 64, "total_tokens": 82,
        "input_tokens_details": {"cached_tokens": 0}}}});
    let pipelines = Pipelines::without_export("test");
    let got = writes(vec![(0, ok(&created())), (0, ok(&done))], &pipelines).await;
    let trailer = got
        .iter()
        .flat_map(|w| w.1.iter())
        .last()
        .expect("a trailer");
    assert_eq!(
        *trailer,
        Item::Trailer {
            stop: Stop::Stop,
            input_tokens: 18,
            output_tokens: 64,
            cached_input_tokens: Some(0),
            reasoning_output_tokens: None
        }
    );
}

#[tokio::test(start_paused = true)]
async fn the_first_token_goes_at_once_then_a_batch_every_fifty_ms() {
    let pipelines = Pipelines::without_export("test");
    let steps = vec![
        (0, ok(&created())),
        (0, ok(&delta("a"))),
        (10, ok(&delta("b"))),
        (20, ok(&delta("c"))),
        (30, ok(&delta("d"))),
        // A pause: the batch "bcd", opened at 10 ms, is due at 60 ms and must not wait for more text.
        (500, ok(&delta("e"))),
        (540, ok(&completed())),
    ];
    let got = writes(steps, &pipelines).await;
    // The header at once; the first token at once, in its own write.
    assert_eq!(got[0].0, 0);
    assert!(
        matches!(got[0].1[0], Item::Header { ref id, ref model, created: Some(1_790_000_000) } if id == "resp_1" && model == "m-stream")
    );
    assert_eq!((got[1].0, texts(&got[1].1)), (0, vec!["a"]));
    // Fifty ms after the batch opened, whatever its size.
    assert_eq!((got[2].0, texts(&got[2].1)), (60, vec!["bcd"]));
    // "e" opens a batch at 500 ms (due 550); the trailer at 540 ms forces it out first, in one write.
    assert_eq!(got[3].0, 540);
    assert_eq!(texts(&got[3].1), ["e"]);
    assert_eq!(
        got[3].1[1],
        Item::Trailer {
            stop: Stop::Stop,
            input_tokens: 12,
            output_tokens: 7,
            cached_input_tokens: Some(4),
            reasoning_output_tokens: Some(2)
        }
    );
    assert_eq!(got.len(), 4);
}

#[tokio::test(start_paused = true)]
async fn sixteen_deltas_flush_early_but_a_count_never_flushes_alone() {
    let pipelines = Pipelines::without_export("test");
    let mut steps = vec![(0, ok(&created())), (0, ok(&delta("0")))];
    // 16 more deltas, one a millisecond: the 16th flushes the batch at 16 ms, before its 50 ms.
    for i in 1..=16 {
        steps.push((i, ok(&delta("x"))));
    }
    // Then 3 deltas and silence: only the clock can flush them.
    for i in 0..3 {
        steps.push((100 + i, ok(&delta("y"))));
    }
    steps.push((400, ok(&completed())));
    let got = writes(steps, &pipelines).await;
    let batches: Vec<(u64, String)> = got
        .iter()
        .flat_map(|(at, items)| texts(items).into_iter().map(move |t| (*at, t.to_owned())))
        .collect();
    assert_eq!(batches[0], (0, "0".to_owned()));
    assert_eq!(batches[1], (16, "x".repeat(16)));
    assert_eq!(
        batches[2],
        (150, "yyy".to_owned()),
        "opened at 100 ms, due at 150 ms"
    );
}

#[tokio::test(start_paused = true)]
async fn nothing_waits_more_than_fifty_ms_after_the_first_token() {
    let pipelines = Pipelines::without_export("test");
    // A token every 7 ms for two seconds.
    let mut steps = vec![(0, ok(&created()))];
    let mut sent_at = Vec::new();
    for i in 0..300u64 {
        steps.push((i * 7, ok(&delta(&format!("{i};")))));
        sent_at.push(i * 7);
    }
    steps.push((2200, ok(&completed())));
    let got = writes(steps, &pipelines).await;
    let mut arrived = std::collections::HashMap::new();
    for (at, items) in &got {
        for text in texts(items) {
            for token in text.split_terminator(';') {
                arrived.insert(token.parse::<usize>().unwrap(), *at);
            }
        }
    }
    assert_eq!(arrived.len(), 300, "every token arrived, in order");
    for (token, at) in arrived {
        let wait = at - sent_at[token];
        assert!(wait <= 50, "token {token} waited {wait} ms");
        if token == 0 {
            assert_eq!(wait, 0);
        }
    }
}

#[tokio::test(start_paused = true)]
async fn an_open_stream_counts_and_a_finished_one_leaves_the_gauge_at_zero() {
    let exporter = InMemoryMetricExporter::default();
    let pipelines = Pipelines::with_exporters(
        "test",
        opentelemetry_sdk::trace::InMemorySpanExporter::default(),
        exporter.clone(),
        opentelemetry_sdk::logs::InMemoryLogExporter::default(),
    );
    let steps = vec![
        (0, ok(&created())),
        (0, ok(&delta("a"))),
        (5, ok(&delta("b"))),
        (400, ok(&completed())),
    ];
    // Open a second stream and leave it unread: it counts while it lives.
    let idle = compact(
        chunks(script(vec![(10_000, ok(&created()))])),
        "m".to_owned(),
        pipelines.telemetry(),
    );
    let mut idle = Box::pin(idle);
    let poll = tokio::time::timeout(Duration::from_millis(1), idle.next()).await;
    assert!(poll.is_err());
    assert_eq!(
        gauge_and_late(&exporter, &pipelines).0,
        1,
        "one stream is open"
    );
    let got = writes(steps, &pipelines).await;
    assert_eq!(got.last().unwrap().0, 400);
    drop(idle);
    let (active, late) = gauge_and_late(&exporter, &pipelines);
    assert_eq!(active, 0, "every stream has ended");
    assert_eq!(late, 0, "on a paused clock every flush runs on time");
}

#[tokio::test(start_paused = true)]
async fn silence_sends_a_keep_alive_every_fifteen_seconds() {
    let pipelines = Pipelines::without_export("test");
    let steps = vec![(0, ok(&created())), (31_000, ok(&completed()))];
    let got = writes(steps, &pipelines).await;
    let alive: Vec<u64> = got
        .iter()
        .filter(|(_, items)| items.contains(&Item::KeepAlive))
        .map(|(at, _)| *at)
        .collect();
    assert_eq!(alive, [15_000, 30_000]);
}

#[tokio::test(start_paused = true)]
async fn reasoning_tool_calls_and_a_length_stop() {
    let pipelines = Pipelines::without_export("test");
    let steps = vec![
        (0, ok(&created())),
        (
            0,
            ok(&json!({"type": "response.reasoning_summary_text.delta", "delta": "think"})),
        ),
        (1, ok(&delta("hi"))),
        (
            2,
            ok(
                &json!({"type": "response.output_item.done", "item": {"type": "function_call", "call_id": "c1", "name": "f", "arguments": "{}"}}),
            ),
        ),
        (
            3,
            ok(
                &json!({"type": "response.incomplete", "response": {"status": "incomplete", "incomplete_details": {"reason": "max_output_tokens"}, "usage": {"input_tokens": 1, "output_tokens": 2}}}),
            ),
        ),
    ];
    let items: Vec<Item> = writes(steps, &pipelines)
        .await
        .into_iter()
        .flat_map(|(_, i)| i)
        .collect();
    assert_eq!(items[1], Item::Reasoning("think".into()));
    assert_eq!(items[2], Item::Text("hi".into()));
    assert_eq!(
        items[3],
        Item::ToolCall {
            call_id: "c1".into(),
            name: "f".into(),
            arguments: "{}".into()
        }
    );
    assert!(matches!(
        items[4],
        Item::Trailer {
            stop: Stop::Length,
            input_tokens: 1,
            output_tokens: 2,
            ..
        }
    ));
}

#[tokio::test(start_paused = true)]
async fn a_stream_that_breaks_ends_with_an_error_item_and_never_a_trailer() {
    let pipelines = Pipelines::without_export("test");
    let cases: Vec<(Vec<Step>, ErrorClass, bool)> = vec![
        // The provider closed the stream before the completed event.
        (
            vec![(0, ok(&created())), (1, ok(&delta("a")))],
            ErrorClass::Closed,
            true,
        ),
        // It went silent past the read timeout.
        (
            vec![(0, ok(&created())), (1, Err(ProviderError::Timeout))],
            ErrorClass::Silent,
            true,
        ),
        // It said it failed.
        (
            vec![
                (0, ok(&created())),
                (
                    1,
                    ok(
                        &json!({"type": "response.failed", "response": {"error": {"message": "SECRET-PROVIDER-TEXT"}}}),
                    ),
                ),
            ],
            ErrorClass::Provider,
            false,
        ),
        // Nothing at all came.
        (vec![], ErrorClass::Closed, true),
    ];
    for (steps, class, retryable) in cases {
        let items: Vec<Item> = writes(steps, &pipelines)
            .await
            .into_iter()
            .flat_map(|(_, i)| i)
            .collect();
        let last = items.last().unwrap();
        let Item::Error {
            class: got,
            retryable: r,
            message,
        } = last
        else {
            panic!("{items:?}")
        };
        assert_eq!((*got, *r), (class, retryable));
        assert!(
            !message.contains("SECRET"),
            "the message is the gateway's own text"
        );
        assert!(!items.iter().any(|i| matches!(i, Item::Trailer { .. })));
    }
}

// ---- Over a real socket ----

async fn read_all(response: reqwest::Response) -> Vec<u8> {
    let mut stream = response.bytes_stream();
    let mut all = Vec::new();
    while let Some(chunk) = stream.next().await {
        all.extend_from_slice(&chunk.unwrap());
    }
    all
}

#[tokio::test]
async fn accept_cbor_seq_gets_the_compact_stream_and_anything_else_gets_sse() {
    let harness = start(Options::default()).await;
    harness.stub.gate.notify_one();
    let body = json!({"model": "m-stream", "input": "hi", "stream": true});
    let response = harness
        .post("/openai/v1/responses", &body)
        .header("accept", "application/cbor-seq")
        .header("accept-encoding", "gzip")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let headers = response.headers().clone();
    assert_eq!(headers["content-type"], "application/cbor-seq");
    assert_eq!(headers["another-stream"], "llm/1");
    assert!(headers["vary"].to_str().unwrap().contains("Accept"));
    assert!(headers.get("content-encoding").is_none());
    let bytes = read_all(response).await;
    let mut decoder = Decoder::new();
    let items = decoder.push(&bytes).unwrap();
    assert!(decoder.finish().is_ok());
    assert!(
        matches!(&items[0], Item::Header { id, model, .. } if id == "resp_abc" && model == "m-stream")
    );
    assert!(matches!(
        items.last(),
        Some(Item::Trailer {
            stop: Stop::Stop,
            input_tokens: 1000,
            output_tokens: 500,
            ..
        })
    ));
    // The usage was recorded from the same pass.
    let events = harness.usage.wait_for(1).await;
    assert_eq!(
        (events[0].prompt_tokens, events[0].completion_tokens),
        (1000, 500)
    );

    for accept in [
        Some("text/event-stream"),
        Some("*/*"),
        Some("application/cbor-seq;q=0"),
        None,
    ] {
        harness.stub.gate.notify_one();
        let mut request = harness.post("/openai/v1/responses", &body);
        if let Some(accept) = accept {
            request = request.header("accept", accept);
        }
        let response = request.send().await.unwrap();
        assert!(
            response.headers()["content-type"]
                .to_str()
                .unwrap()
                .starts_with("text/event-stream"),
            "{accept:?}"
        );
        assert!(
            String::from_utf8(read_all(response).await)
                .unwrap()
                .contains("response.completed")
        );
    }
}

#[tokio::test]
async fn the_compact_first_item_is_not_held_for_the_rest() {
    let harness = start(Options::default()).await;
    let response = harness
        .post(
            "/openai/v1/responses",
            &json!({"model": "m-stream", "input": "hi", "stream": true}),
        )
        .header("accept", "application/cbor-seq")
        .send()
        .await
        .unwrap();
    let mut stream = response.bytes_stream();
    // The stub sends `response.created`, then waits for the gate: the header item must arrive before it opens.
    let first = tokio::time::timeout(Duration::from_secs(5), stream.next())
        .await
        .expect("the header item arrives before the answer ends")
        .unwrap()
        .unwrap();
    let items = Decoder::new().push(&first).unwrap();
    assert!(matches!(items[0], Item::Header { .. }));
    harness.stub.gate.notify_one();
    while stream.next().await.is_some() {}
}

#[tokio::test]
async fn a_whole_json_answer_and_a_provider_error_stay_json_whatever_accept_says() {
    let harness = start(Options::default()).await;
    for model in ["m-json", "m-fail"] {
        let response = harness
            .post(
                "/openai/v1/responses",
                &json!({"model": model, "input": "hi", "stream": model == "m-fail"}),
            )
            .header("accept", "application/cbor-seq")
            .send()
            .await
            .unwrap();
        assert_eq!(
            response.headers()["content-type"],
            "application/json",
            "{model}"
        );
    }
}

#[tokio::test]
async fn accept_cbor_seq_wins_over_the_body_and_the_call_is_metered_once() {
    let harness = start(Options::default()).await;
    // No `stream` at all, and `stream: false`: both get the compact stream, and both go upstream streamed.
    for body in [
        json!({"model": "m-stream", "input": "hi"}),
        json!({"model": "m-stream", "input": "hi", "stream": false}),
    ] {
        harness.stub.gate.notify_one();
        let response = harness
            .post("/openai/v1/responses", &body)
            .header("accept", "application/cbor-seq")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200, "{body}");
        assert_eq!(response.headers()["content-type"], "application/cbor-seq");
        assert_eq!(response.headers()["another-stream"], "llm/1");
        let mut decoder = Decoder::new();
        let items = decoder.push(&read_all(response).await).unwrap();
        assert!(decoder.finish().is_ok(), "{body}");
        assert!(matches!(items[0], Item::Header { .. }));
        assert!(matches!(items.last(), Some(Item::Trailer { .. })));
    }
    let seen = harness.stub.seen.lock().await.clone();
    assert!(
        seen.iter().all(|s| s.body["stream"] == json!(true)),
        "the provider is always asked to stream"
    );
    // Two calls, two usage records, each once.
    let events = harness.usage.wait_for(2).await;
    assert_eq!(events.len(), 2);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(harness.usage.events().await.len(), 2);
    assert_ne!(events[0].event_id, events[1].event_id);
    // Without the Accept, `stream: false` stays JSON and is not forced.
    let response = harness
        .post(
            "/openai/v1/responses",
            &json!({"model": "m-json", "input": "hi", "stream": false}),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(response.headers()["content-type"], "application/json");
    let seen = harness.stub.seen.lock().await.clone();
    assert_eq!(seen.last().unwrap().body["stream"], json!(false));
}

#[tokio::test(start_paused = true)]
async fn a_delta_is_read_the_same_whatever_else_the_event_carries_or_escapes() {
    // The fast read of a text delta must agree with the full read on every shape that is still a delta: extra
    // fields, escapes in the text and in `type`, a repeated key (the last wins), and a `delta` that is not text
    // (the event is skipped, as before).
    let pipelines = Pipelines::without_export("test");
    let raw = |s: &str| Ok(Bytes::from(format!("data: {s}\n\n")));
    let steps = vec![
        (0, ok(&created())),
        (
            0,
            raw(
                r#"{"type":"response.output_text.delta","item_id":"i","output_index":0,"logprobs":[],"delta":"aé\n\"q\""}"#,
            ),
        ),
        (
            1,
            raw(r#"{"type":"response.output_text.delta","delta":"b"}"#),
        ),
        (
            2,
            raw(r#"{"type":"response.output_text.delta","delta":"x","delta":"c"}"#),
        ),
        (
            3,
            raw(r#"{"type":"response.output_text.delta","delta":{"not":"text"}}"#),
        ),
        (4, raw(r#"{"delta":"no type"}"#)),
        (60, ok(&completed())),
    ];
    let got = writes(steps, &pipelines).await;
    let all: Vec<&str> = got.iter().flat_map(|w| texts(&w.1)).collect();
    assert_eq!(all, ["a\u{e9}\n\"q\"", "bc"]);
}
