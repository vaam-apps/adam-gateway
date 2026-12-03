//! The OpenTelemetry output, read back from in-memory exporters: spans, metrics and logs against the
//! GenAI conventions (semantic-conventions-genai v0.1.0, read 2026-11-30), and the line that holds
//! above all of them: no prompt, completion, key or instruction is in any signal.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "common.rs"]
mod common;

use std::collections::{BTreeMap, BTreeSet};

use adam_gateway::telemetry::Pipelines;
use common::{Options, PROVIDER_KEY, start};
use futures_util::StreamExt as _;
use opentelemetry::Value as OtelValue;
use opentelemetry_sdk::logs::InMemoryLogExporter;
use opentelemetry_sdk::metrics::InMemoryMetricExporter;
use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData};
use opentelemetry_sdk::trace::InMemorySpanExporter;
use serde_json::json;

/// Every attribute name of the GenAI registry and tables at the version followed.
fn registry() -> BTreeSet<String> {
    include_str!("fixtures/gen-ai-attributes-v0.1.0.txt")
        .lines()
        .filter(|line| !line.starts_with('#') && !line.is_empty())
        .map(str::to_owned)
        .collect()
}

/// The opt-in content attributes and events: never emitted.
const CONTENT: [&str; 12] = [
    "gen_ai.input.messages",
    "gen_ai.input.messages_ref",
    "gen_ai.output.messages",
    "gen_ai.output.messages_ref",
    "gen_ai.system_instructions",
    "gen_ai.system_instructions_ref",
    "gen_ai.tool.definitions",
    "gen_ai.tool.definitions_ref",
    "gen_ai.prompt.variables",
    "gen_ai.tool.call.arguments",
    "gen_ai.tool.call.result",
    "gen_ai.client.inference.operation.details",
];

struct Exporters {
    spans: InMemorySpanExporter,
    metrics: InMemoryMetricExporter,
    logs: InMemoryLogExporter,
}

fn pipelines() -> (Pipelines, Exporters) {
    let exporters = Exporters {
        spans: InMemorySpanExporter::default(),
        metrics: InMemoryMetricExporter::default(),
        logs: InMemoryLogExporter::default(),
    };
    (
        Pipelines::with_exporters(
            "test",
            exporters.spans.clone(),
            exporters.metrics.clone(),
            exporters.logs.clone(),
        ),
        exporters,
    )
}

const SECRET_PROMPT: &str = "PROMPT-SENTINEL-the-patient-has-a-rare-condition";
const SECRET_SYSTEM: &str = "SYSTEM-SENTINEL-never-reveal-the-launch-date";
const SECRET_ANSWER: &str = "the answer";

/// One streamed call and one whole call, each carrying text that must never be exported.
async fn run_traffic(harness: &common::Harness) {
    let caller_trace = "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01";
    let body = json!({"model": "m-json", "input": SECRET_PROMPT, "instructions": SECRET_SYSTEM, "max_output_tokens": 77,
        "temperature": 0.25, "top_p": 0.9, "seed": 7, "reasoning": {"effort": "high"}, "conversation": "conv_42",
        "tools": [{"type": "function", "name": "get_weather", "description": SECRET_PROMPT}], "user": "person@example.com"});
    let response = harness
        .post("/openai/v1/responses", &body)
        .header("traceparent", caller_trace)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let streamed = harness
        .post(
            "/openai/v1/responses",
            &json!({"model": "m-stream", "input": SECRET_PROMPT, "stream": true}),
        )
        .send()
        .await
        .unwrap();
    let mut stream = streamed.bytes_stream();
    let _ = stream.next().await;
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    harness.stub.gate.notify_one();
    while stream.next().await.is_some() {}
    harness.usage.wait_for(2).await;
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    harness.pipelines.flush();
}

fn attributes(span: &opentelemetry_sdk::trace::SpanData) -> BTreeMap<String, OtelValue> {
    span.attributes
        .iter()
        .map(|kv| (kv.key.to_string(), kv.value.clone()))
        .collect()
}

#[tokio::test]
async fn a_call_makes_a_client_inference_span_with_the_genai_attributes() {
    let (pipes, exporters) = pipelines();
    let harness = start(Options {
        pipelines: Some(pipes),
        ..Options::default()
    })
    .await;
    run_traffic(&harness).await;
    let spans = exporters.spans.get_finished_spans().unwrap();
    let client = spans
        .iter()
        .find(|s| s.name == "responses json-model")
        .expect("the client span, named `{operation} {model}`");

    // A CLIENT span, a child of the caller's `traceparent` when no request span is current (here there is no
    // request span: in production `adam_service`'s request span is its parent).
    assert_eq!(client.span_kind, opentelemetry::trace::SpanKind::Client);
    assert!(client.parent_span_is_remote);
    assert_eq!(
        client.span_context.trace_id().to_string(),
        "0af7651916cd43dd8448eb211c80319c"
    );
    assert_eq!(client.parent_span_id.to_string(), "b7ad6b7169203331");
    assert!(
        !spans
            .iter()
            .any(|s| s.span_kind == opentelemetry::trace::SpanKind::Server),
        "the HTTP server span is adam_service's, not the gateway's"
    );
    let a = attributes(client);
    let text = |key: &str| a[key].as_str().to_string();
    assert_eq!(text("gen_ai.operation.name"), "responses");
    assert_eq!(text("gen_ai.provider.name"), "openai");
    assert_eq!(text("gen_ai.request.model"), "json-model");
    assert_eq!(text("gen_ai.response.model"), "json-model-0731");
    assert_eq!(text("gen_ai.response.id"), "resp_abc");
    assert_eq!(text("server.address"), "127.0.0.1");
    assert!(matches!(a["server.port"], OtelValue::I64(port) if port > 0));
    assert_eq!(a["gen_ai.request.max_tokens"], OtelValue::I64(77));
    assert_eq!(a["gen_ai.request.temperature"], OtelValue::F64(0.25));
    assert_eq!(a["gen_ai.request.top_p"], OtelValue::F64(0.9));
    assert_eq!(a["gen_ai.request.seed"], OtelValue::I64(7));
    assert_eq!(text("gen_ai.request.reasoning.level"), "high");
    assert_eq!(text("gen_ai.conversation.id"), "conv_42");
    assert_eq!(a["gen_ai.usage.input_tokens"], OtelValue::I64(1000));
    assert_eq!(a["gen_ai.usage.output_tokens"], OtelValue::I64(500));
    assert_eq!(
        a["gen_ai.usage.cache_read.input_tokens"],
        OtelValue::I64(400)
    );
    assert_eq!(
        a["gen_ai.usage.reasoning.output_tokens"],
        OtelValue::I64(120)
    );
    match &a["gen_ai.response.finish_reasons"] {
        OtelValue::Array(opentelemetry::Array::String(reasons)) => assert_eq!(
            reasons.iter().map(|r| r.as_str()).collect::<Vec<_>>(),
            ["stop"]
        ),
        other => panic!("finish_reasons is a string array, got {other:?}"),
    }
    assert_eq!(text("openai.api.type"), "responses");
}

#[tokio::test]
async fn the_provider_receives_the_clients_traceparent() {
    let (pipes, exporters) = pipelines();
    let harness = start(Options {
        pipelines: Some(pipes),
        ..Options::default()
    })
    .await;
    run_traffic(&harness).await;
    let spans = exporters.spans.get_finished_spans().unwrap();
    let client = spans
        .iter()
        .find(|s| s.name == "responses json-model")
        .unwrap();
    let seen = harness.stub.seen.lock().await.clone();
    let traceparent = seen[0]
        .headers
        .get("traceparent")
        .expect("traceparent reached the provider");
    let want = format!(
        "00-{}-{}-01",
        client.span_context.trace_id(),
        client.span_context.span_id()
    );
    assert_eq!(traceparent, &want);
}

#[tokio::test]
async fn every_attribute_name_is_the_registrys_and_no_content_attribute_is_ever_set() {
    let (pipes, exporters) = pipelines();
    let harness = start(Options {
        pipelines: Some(pipes),
        ..Options::default()
    })
    .await;
    run_traffic(&harness).await;
    let registry = registry();
    let mut keys: BTreeSet<String> = BTreeSet::new();
    for span in exporters.spans.get_finished_spans().unwrap() {
        keys.extend(attributes(&span).into_keys());
        assert!(
            span.events.events.is_empty(),
            "no span event: the content events are off"
        );
    }
    for resource in exporters.metrics.get_finished_metrics().unwrap() {
        for scope in resource.scope_metrics() {
            for metric in scope.metrics() {
                let points: Vec<Vec<opentelemetry::KeyValue>> = match metric.data() {
                    AggregatedMetrics::F64(MetricData::Histogram(h)) => h
                        .data_points()
                        .map(|p| p.attributes().cloned().collect())
                        .collect(),
                    AggregatedMetrics::U64(MetricData::Histogram(h)) => h
                        .data_points()
                        .map(|p| p.attributes().cloned().collect())
                        .collect(),
                    AggregatedMetrics::U64(MetricData::Sum(s)) => s
                        .data_points()
                        .map(|p| p.attributes().cloned().collect())
                        .collect(),
                    _ => Vec::new(),
                };
                for attrs in points {
                    keys.extend(attrs.into_iter().map(|kv| kv.key.to_string()));
                }
            }
        }
    }
    for log in exporters.logs.get_emitted_logs().unwrap() {
        keys.extend(log.record.attributes_iter().map(|(k, _)| k.to_string()));
    }
    let genai: Vec<&String> = keys.iter().filter(|k| k.starts_with("gen_ai.")).collect();
    assert!(
        genai.len() > 12,
        "the GenAI attributes are there: {genai:?}"
    );
    for key in &genai {
        assert!(
            registry.contains(*key),
            "{key} is not an attribute of the GenAI registry (v0.1.0)"
        );
        assert!(!CONTENT.contains(&key.as_str()), "{key} carries content");
    }
    // Nothing else invents a `gen_ai`-looking or deprecated name.
    for deprecated in [
        "gen_ai.usage.prompt_tokens",
        "gen_ai.usage.completion_tokens",
        "gen_ai.system",
    ] {
        assert!(!keys.contains(deprecated), "{deprecated} is deprecated");
    }
}

#[tokio::test]
async fn the_metrics_are_the_conventions_with_their_buckets() {
    let (pipes, exporters) = pipelines();
    let harness = start(Options {
        pipelines: Some(pipes),
        ..Options::default()
    })
    .await;
    run_traffic(&harness).await;
    let mut found: BTreeMap<String, (String, String, Vec<f64>)> = BTreeMap::new();
    for resource in exporters.metrics.get_finished_metrics().unwrap() {
        for scope in resource.scope_metrics() {
            for metric in scope.metrics() {
                let bounds = match metric.data() {
                    AggregatedMetrics::F64(MetricData::Histogram(h)) => {
                        h.data_points().next().map(|p| p.bounds().collect())
                    }
                    AggregatedMetrics::U64(MetricData::Histogram(h)) => {
                        h.data_points().next().map(|p| p.bounds().collect())
                    }
                    _ => None,
                };
                found.insert(
                    metric.name().to_owned(),
                    (
                        metric.unit().to_owned(),
                        format!("{:?}", metric.data()).chars().take(0).collect(),
                        bounds.unwrap_or_default(),
                    ),
                );
            }
        }
    }
    let seconds = [
        0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0,
    ];
    let tokens = [
        1.0,
        4.0,
        16.0,
        64.0,
        256.0,
        1024.0,
        4096.0,
        16384.0,
        65536.0,
        262_144.0,
        1_048_576.0,
        4_194_304.0,
        16_777_216.0,
        67_108_864.0,
    ];
    let histograms: [(&str, &str, &[f64]); 7] = [
        ("gen_ai.client.inference.duration", "s", &seconds),
        ("gen_ai.client.inference.time_to_first_chunk", "s", &seconds),
        (
            "gen_ai.client.inference.operation.input_tokens",
            "{token}",
            &tokens,
        ),
        (
            "gen_ai.client.inference.operation.output_tokens",
            "{token}",
            &tokens,
        ),
        ("gen_ai.server.request.duration", "s", &seconds),
        (
            "gen_ai.server.time_to_first_token",
            "s",
            &[
                0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
            ],
        ),
        (
            "gen_ai.server.time_per_output_token",
            "s",
            &[0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0],
        ),
    ];
    for (name, unit, buckets) in histograms {
        let (found_unit, _, bounds) = found
            .get(name)
            .unwrap_or_else(|| panic!("{name} is not exported; have {:?}", found.keys()));
        assert_eq!(found_unit, unit, "{name}");
        assert_eq!(bounds.as_slice(), buckets, "{name}'s buckets");
    }
    for counter in [
        "gen_ai.client.inference.usage.input_tokens",
        "gen_ai.client.inference.usage.output_tokens",
        "gen_ai.client.inference.usage.cache_read.input_tokens",
        "gen_ai.client.inference.usage.reasoning.output_tokens",
    ] {
        assert_eq!(
            found.get(counter).map(|m| m.0.as_str()),
            Some("{token}"),
            "{counter}"
        );
    }
    // Totals: two calls (1000 in, 500 out each).
    let mut input_total = 0;
    for resource in exporters.metrics.get_finished_metrics().unwrap() {
        for scope in resource.scope_metrics() {
            for metric in scope
                .metrics()
                .filter(|m| m.name() == "gen_ai.client.inference.usage.input_tokens")
            {
                if let AggregatedMetrics::U64(MetricData::Sum(sum)) = metric.data() {
                    input_total += sum
                        .data_points()
                        .map(opentelemetry_sdk::metrics::data::SumDataPoint::value)
                        .sum::<u64>();
                }
            }
        }
    }
    assert_eq!(input_total, 2000);
}

#[tokio::test]
async fn the_usage_event_is_a_log_record_of_facts_and_the_account() {
    let (pipes, exporters) = pipelines();
    let telemetry_sink = adam_gateway::usage::OtelLogSink::new(&pipes.telemetry());
    let harness = start(Options {
        pipelines: Some(pipes),
        usage: Some(std::sync::Arc::new(telemetry_sink)),
        ..Options::default()
    })
    .await;
    let response = harness
        .post(
            "/openai/v1/responses",
            &json!({"model": "m-json", "input": SECRET_PROMPT}),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    harness.pipelines.flush();
    let logs = exporters.logs.get_emitted_logs().unwrap();
    assert_eq!(logs.len(), 1, "one usage record");
    let record = &logs[0].record;
    assert_eq!(record.event_name(), Some("another.llm_gateway.usage"));
    let attrs: BTreeMap<String, String> = record
        .attributes_iter()
        .map(|(k, v)| (k.to_string(), format!("{v:?}")))
        .collect();
    for (key, want) in [
        ("account_id", "acc_test"),
        ("model", "m-json"),
        ("operation", "responses"),
        ("azp", "phone"),
    ] {
        assert!(attrs[key].contains(want), "{key} = {}", attrs[key]);
    }
    // Facts only: the collector prices the call.
    assert!(
        !attrs.keys().any(|key| key.contains("cost")),
        "the usage record carries no cost: {attrs:?}"
    );
    assert!(attrs["provider"].contains("stub"), "{}", attrs["provider"]);
    assert!(attrs.contains_key("duration_ms"));
    for key in [
        "event_id",
        "prompt_tokens",
        "completion_tokens",
        "total_tokens",
        "cached_tokens",
        "reasoning_tokens",
        "gen_ai.usage.input_tokens",
    ] {
        assert!(attrs.contains_key(key), "{key}");
    }
    assert!(record.trace_context().is_some(), "joined to its trace");
}

#[tokio::test]
async fn no_prompt_instruction_answer_or_key_is_in_any_signal() {
    let (pipes, exporters) = pipelines();
    let sink = adam_gateway::usage::OtelLogSink::new(&pipes.telemetry());
    let harness = start(Options {
        pipelines: Some(pipes),
        usage: Some(std::sync::Arc::new(sink)),
        ..Options::default()
    })
    .await;
    run_traffic(&harness).await;
    let mut everything = String::new();
    for span in exporters.spans.get_finished_spans().unwrap() {
        everything.push_str(&format!("{span:?}"));
    }
    for resource in exporters.metrics.get_finished_metrics().unwrap() {
        everything.push_str(&format!("{resource:?}"));
    }
    for log in exporters.logs.get_emitted_logs().unwrap() {
        everything.push_str(&format!("{:?}", log.record));
    }
    assert!(
        everything.contains("gen_ai.usage.input_tokens"),
        "the signals are not empty"
    );
    for secret in [
        SECRET_PROMPT,
        SECRET_SYSTEM,
        SECRET_ANSWER,
        "get_weather",
        "person@example.com",
        PROVIDER_KEY,
        "the-callers-own-token",
    ] {
        assert!(!everything.contains(secret), "a signal carries {secret:?}");
    }
}

/// The join the dashboards rely on: in production the request span is `adam_service`'s, made on the
/// same tracer provider; the GenAI inference span is its child, so one trace holds the HTTP request and
/// the model call, under one `service.name`.
#[test]
fn the_inference_span_is_a_child_of_the_current_request_span() {
    use adam_gateway::provider::ProviderTarget;
    use adam_gateway::telemetry::{InferenceTarget, Outcome};
    use opentelemetry::trace::TracerProvider as _;
    use tracing_subscriber::layer::SubscriberExt as _;

    let (pipes, exporters) = pipelines();
    let telemetry = pipes.telemetry();
    let layer =
        tracing_opentelemetry::layer().with_tracer(pipes.tracer_provider().tracer("request"));
    let subscriber = tracing_subscriber::registry().with(layer);
    let provider = ProviderTarget {
        name: "openai".to_owned(),
        address: "provider.example".to_owned(),
        port: 443,
        transport: adam_gateway::provider::UpstreamTransport::Sse,
    };
    let entry = common::entry("m-json", "json-model", &["text"]);
    tracing::subscriber::with_default(subscriber, || {
        let request = tracing::info_span!("request");
        let _entered = request.enter();
        let mut obs = telemetry.begin(
            &axum::http::HeaderMap::new(),
            adam_gateway::wire::Wire::Responses,
        );
        let _ = obs.inference(
            &InferenceTarget {
                provider: &provider,
                entry: &entry,
            },
            &json!({"model": "m-json"}),
        );
        obs.finish(&Outcome {
            status: 200,
            ..Outcome::default()
        });
    });
    pipes.flush();
    let spans = exporters.spans.get_finished_spans().unwrap();
    let request = spans
        .iter()
        .find(|s| s.name == "request")
        .expect("the request span");
    let client = spans
        .iter()
        .find(|s| s.name == "responses json-model")
        .expect("the inference span");
    assert_eq!(client.parent_span_id, request.span_context.span_id());
    assert_eq!(
        client.span_context.trace_id(),
        request.span_context.trace_id()
    );
}
