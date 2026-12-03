//! The gateway's CPU-bound stream path, with no network and no model: the SSE reader, and the whole
//! provider-SSE-to-compact conversion on a paused-free clock.
//!
//! Run: `cargo bench -p adam-gateway --bench compact`. One line per stage with p50, p99 and mean in
//! nanoseconds. `harness = false`: only `std::time`.

use std::time::Instant;

use adam_gateway::compact::compact;
use adam_gateway::event::{UsageTap, decode_responses};
use adam_gateway::provider::ProviderError;
use adam_gateway::provider::sse_chunks;
use adam_gateway::sse::SseReader;
use adam_gateway::telemetry::Pipelines;
use bytes::Bytes;
use futures_util::StreamExt as _;

const ANSWERS: usize = 300;

fn event(kind: &str, data: &str) -> Bytes {
    Bytes::from(format!("event: {kind}\ndata: {data}\n\n"))
}

/// One answer: created, `tokens` text deltas, completed (the shapes of the load study).
fn answer(tokens: usize) -> Vec<Bytes> {
    let mut v = vec![event(
        "response.created",
        r#"{"type":"response.created","response":{"id":"resp_1","created_at":1790000000,"status":"in_progress"}}"#,
    )];
    for i in 0..tokens {
        v.push(event(
            "response.output_text.delta",
            &format!(r#"{{"type":"response.output_text.delta","delta":" tok{i}"}}"#),
        ));
    }
    v.push(event(
        "response.completed",
        &format!(
            r#"{{"type":"response.completed","response":{{"id":"resp_1","status":"completed","usage":{{"input_tokens":120,"output_tokens":{tokens},"input_tokens_details":{{"cached_tokens":0}}}}}}}}"#
        ),
    ));
    v
}

fn report(name: &str, mut ns: Vec<u64>, unit: &str) {
    ns.sort_unstable();
    let p = |q: f64| ns[((ns.len() as f64 * q) as usize).min(ns.len() - 1)];
    let mean = ns.iter().sum::<u64>() as f64 / ns.len() as f64;
    println!(
        "{name:<46} p50 {:>10} ns  p99 {:>10} ns  mean {:>12.0} ns  per {unit}  n {}",
        p(0.5),
        p(0.99),
        mean,
        ns.len()
    );
}

fn main() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .expect("runtime");
    for tokens in [500_usize, 4000] {
        let events = answer(tokens);
        let bytes: usize = events.iter().map(Bytes::len).sum();
        println!(
            "answer of {tokens} tokens: {} events, {bytes} bytes of SSE",
            events.len()
        );
        let mut ns = Vec::new();
        for _ in 0..ANSWERS {
            let mut reader = SseReader::new();
            let t = Instant::now();
            for e in &events {
                std::hint::black_box(reader.feed(e));
            }
            ns.push(u64::try_from(t.elapsed().as_nanos()).unwrap_or(u64::MAX));
        }
        report(
            &format!("sse reader, {tokens}-token answer"),
            ns.clone(),
            "answer",
        );
        report(
            &format!("sse reader per event ({tokens})"),
            ns.iter().map(|n| n / events.len() as u64).collect(),
            "event",
        );

        let mut ns = Vec::new();
        for _ in 0..ANSWERS {
            let mut tap = UsageTap::new();
            let mut reader = SseReader::new();
            let t = Instant::now();
            for e in &events {
                let decoded: Vec<_> = reader.feed(e).iter().map(|d| decode_responses(d)).collect();
                tap.feed(&decoded);
            }
            std::hint::black_box(tap.finish());
            ns.push(u64::try_from(t.elapsed().as_nanos()).unwrap_or(u64::MAX));
        }
        report(
            &format!("sse reader + decode + usage tap per event ({tokens})"),
            ns.iter().map(|n| n / events.len() as u64).collect(),
            "event",
        );

        let pipelines = Pipelines::without_export("bench");
        let mut ns = Vec::new();
        for _ in 0..ANSWERS {
            let steps: Vec<Result<Bytes, ProviderError>> = events.iter().cloned().map(Ok).collect();
            let upstream = futures_util::stream::iter(steps);
            let t = Instant::now();
            let out = rt.block_on(async {
                let mut body = compact(
                    sse_chunks(upstream).boxed(),
                    "m".to_owned(),
                    pipelines.telemetry(),
                );
                let mut n = 0_usize;
                while let Some(chunk) = body.next().await {
                    n += chunk.expect("chunk").len();
                }
                n
            });
            ns.push(u64::try_from(t.elapsed().as_nanos()).unwrap_or(u64::MAX));
            std::hint::black_box(out);
        }
        report(
            &format!("compact(), {tokens}-token answer"),
            ns.clone(),
            "answer",
        );
        report(
            &format!("compact() per event ({tokens})"),
            ns.iter().map(|n| n / events.len() as u64).collect(),
            "event",
        );
    }
}
