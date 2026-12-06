//! OpenTelemetry, following the GenAI semantic conventions (ADR-0058).
//!
//! **One pipeline, the repository's.** The gateway installs `adam_service`'s telemetry
//! (`TelemetrySettings::init`): the same resource (`service.name`, `service.version`), the same OTLP
//! exporter and headers, the same log filter, the same `http_requests_total` and
//! `http_request_duration_seconds`, and the request span that takes the caller's `traceparent`. This
//! module adds the GenAI signals **beside** them, on the guard's tracer provider, the global meter and
//! the guard's logger provider. A dashboard joins them by `service.name` and by trace: the GenAI
//! inference span is a child of the request span.
//!
//! **Followed:** `open-telemetry/semantic-conventions-genai` v0.1.0 (tag `v0.1.0`, commit
//! `d0e74ba6c48bcc4ded473b1828a8212f06b23753`, which builds on semantic-conventions 1.45.0),
//! *verified 2026-11-30* by reading `docs/gen-ai/client-inference.md`, `gen-ai-metrics.md`,
//! `gen-ai-token-metrics.md` and `openai.md`. Every GenAI signal in that release is *Development*.
//!
//! | Signal | Name | Role |
//! |---|---|---|
//! | span, kind `CLIENT` | `{gen_ai.operation.name} {gen_ai.request.model}` (`gen_ai.client.inference`) | the call to the provider: every `gen_ai.*` attribute that applies; child of the request span |
//! | metrics, as the **client** of the provider | `gen_ai.client.inference.duration`, `.time_to_first_chunk`, `.usage.*`, `.operation.*` | |
//! | metrics, as the **model server** of the caller | `gen_ai.server.request.duration`, `gen_ai.server.time_to_first_token`, `gen_ai.server.time_per_output_token` | |
//! | log record | `another.llm_gateway.usage` | the usage facts ([`crate::usage`]); **no cost** |
//!
//! **Prompts and completions are never exported.** The opt-in attributes and events
//! (`gen_ai.input.messages`, `gen_ai.output.messages`, `gen_ai.system_instructions`,
//! `gen_ai.tool.definitions`, `gen_ai.client.inference.operation.details`, ...) are not implemented,
//! there is no switch to turn them on, and `tests/telemetry.rs` proves no signal carries a prompt.
//! No account, person or key is a metric label; the account id appears on the usage log record alone.

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::http::{HeaderMap, HeaderName, HeaderValue};
use opentelemetry::metrics::{Counter, Gauge, Histogram, Meter, MeterProvider as _, UpDownCounter};
use opentelemetry::propagation::{Extractor, Injector, TextMapPropagator as _};
use opentelemetry::trace::{
    SpanKind, Status, TraceContextExt as _, Tracer as _, TracerProvider as _,
};
use opentelemetry::{Context, KeyValue};
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::logs::{LogExporter, SdkLogger, SdkLoggerProvider};
use opentelemetry_sdk::metrics::SdkMeterProvider;
use opentelemetry_sdk::metrics::exporter::PushMetricExporter;
use opentelemetry_sdk::propagation::TraceContextPropagator;
use opentelemetry_sdk::trace::{SdkTracer, SdkTracerProvider, SpanExporter};
use serde_json::Value;

use crate::catalogue::ModelEntry;
use crate::provider::{ProviderTarget, UpstreamTransport};
use crate::tokens::ResponseMeta;
use crate::wire::Wire;

/// The buckets the conventions set for durations, in seconds.
pub const DURATION_BUCKETS: [f64; 12] = [
    0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0,
];
/// For `gen_ai.server.time_to_first_token`.
pub const TIME_TO_FIRST_TOKEN_BUCKETS: [f64; 13] = [
    0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
];
/// For `gen_ai.server.time_per_output_token`.
pub const TIME_PER_OUTPUT_TOKEN_BUCKETS: [f64; 10] =
    [0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0];
/// For `gen_ai.client.inference.operation.input_tokens` and `.output_tokens`.
pub const TOKEN_BUCKETS: [f64; 14] = [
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

/// Three SDK pipelines over exporters a **test** supplies (in-memory ones). Production uses
/// [`Telemetry::from_shared`] and `adam_service`'s own pipeline.
#[must_use = "dropping the pipelines flushes and stops export"]
pub struct Pipelines {
    tracer: SdkTracerProvider,
    meter: SdkMeterProvider,
    logger: SdkLoggerProvider,
}

fn resource(service: &str) -> Resource {
    Resource::builder()
        .with_service_name(service.to_owned())
        .with_attribute(KeyValue::new("service.version", env!("CARGO_PKG_VERSION")))
        .build()
}

impl Pipelines {
    /// Pipelines that create spans, metrics and logs and export none of them (a test that reads nothing back).
    pub fn without_export(service: &str) -> Self {
        Self {
            tracer: SdkTracerProvider::builder()
                .with_resource(resource(service))
                .build(),
            meter: SdkMeterProvider::builder()
                .with_resource(resource(service))
                .build(),
            logger: SdkLoggerProvider::builder()
                .with_resource(resource(service))
                .build(),
        }
    }

    /// Pipelines into exporters the caller supplies: the in-memory ones of a test.
    pub fn with_exporters(
        service: &str,
        spans: impl SpanExporter + 'static,
        metrics: impl PushMetricExporter,
        logs: impl LogExporter + 'static,
    ) -> Self {
        let reader = opentelemetry_sdk::metrics::PeriodicReader::builder(metrics)
            .with_interval(Duration::from_secs(3600))
            .build();
        Self {
            tracer: SdkTracerProvider::builder()
                .with_simple_exporter(spans)
                .with_resource(resource(service))
                .build(),
            meter: SdkMeterProvider::builder()
                .with_reader(reader)
                .with_resource(resource(service))
                .build(),
            logger: SdkLoggerProvider::builder()
                .with_simple_exporter(logs)
                .with_resource(resource(service))
                .build(),
        }
    }

    /// The tracer provider, for a test that installs the `tracing` bridge as `adam_service` does.
    #[must_use]
    pub fn tracer_provider(&self) -> &SdkTracerProvider {
        &self.tracer
    }

    /// The instruments and the logger over these pipelines.
    #[must_use]
    pub fn telemetry(&self) -> Telemetry {
        Telemetry::new(&self.tracer, &self.meter, &self.logger)
    }

    /// Push buffered metrics now (a test reads them straight after).
    pub fn flush(&self) {
        let _ = self.meter.force_flush();
        let _ = self.tracer.force_flush();
        let _ = self.logger.force_flush();
    }
}

impl Drop for Pipelines {
    fn drop(&mut self) {
        // Errors here have nowhere useful to go: the process is ending.
        let _ = self.tracer.shutdown();
        let _ = self.meter.shutdown();
        let _ = self.logger.shutdown();
    }
}

/// Keeps one stream in `llm_streams_active`.
pub struct StreamGuard(Telemetry);

impl Drop for StreamGuard {
    fn drop(&mut self) {
        (self.0).0.i.streams_active.add(-1, &[]);
    }
}

/// The flush delay's buckets, in seconds: the load study's targets (10 ms and 25 ms at p99) sit on edges.
const FLUSH_DELAY_BUCKETS: [f64; 11] = [
    0.0, 0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0,
];

struct Instruments {
    // Spec metrics, as the client of the provider.
    client_duration: Histogram<f64>,
    client_first_chunk: Histogram<f64>,
    input_tokens: Counter<u64>,
    output_tokens: Counter<u64>,
    cache_read_tokens: Counter<u64>,
    cache_creation_tokens: Counter<u64>,
    reasoning_tokens: Counter<u64>,
    op_input_tokens: Histogram<u64>,
    op_output_tokens: Histogram<u64>,
    // Spec metrics, as the model server of the caller.
    server_duration: Histogram<f64>,
    server_first_token: Histogram<f64>,
    server_per_output_token: Histogram<f64>,
    // The gateway's own, named as the repository's other metrics are.
    usage_missing: Counter<u64>,
    usage_sink_failures: Counter<u64>,
    response_store_failures: Counter<u64>,
    response_upstream_delete_failures: Counter<u64>,
    upstream_fallbacks: Counter<u64>,
    upstream_picks: Counter<u64>,
    budget_decisions: Counter<u64>,
    rate_limited: Counter<u64>,
    // The debit toward adam-treasury (`debit.rs`).
    debit_total: Counter<u64>,
    debit_retries: Counter<u64>,
    debit_pending: UpDownCounter<i64>,
    debit_outbox: Gauge<u64>,
    // The reconciler's own (`reconcile.rs`, ADR-AG-0008).
    reconcile_total: Counter<u64>,
    // The Responses WebSocket mode's own (ADR-AG-0002).
    websocket_opened: Counter<u64>,
    websocket_closed: Counter<u64>,
    websocket_frames_refused: Counter<u64>,
    // The compact stream's own (the load study of ADR-0058).
    streams_active: UpDownCounter<i64>,
    flush_delay: Histogram<f64>,
    flush_late: Counter<u64>,
}

struct Shared {
    tracer: SdkTracer,
    logger: SdkLogger,
    propagator: TraceContextPropagator,
    i: Instruments,
}

/// The gateway's telemetry: cheap to clone.
#[derive(Clone)]
pub struct Telemetry(Arc<Shared>);

fn seconds(
    meter: &Meter,
    name: &'static str,
    description: &'static str,
    buckets: &[f64],
) -> Histogram<f64> {
    meter
        .f64_histogram(name)
        .with_description(description)
        .with_unit("s")
        .with_boundaries(buckets.to_vec())
        .build()
}

impl Telemetry {
    fn new(
        tracer: &SdkTracerProvider,
        meter: &SdkMeterProvider,
        logger: &SdkLoggerProvider,
    ) -> Self {
        use opentelemetry::logs::LoggerProvider as _;
        Self::from_parts(
            tracer.tracer("another-llm-gateway"),
            &meter.meter("another-llm-gateway"),
            logger.logger("another-llm-gateway"),
        )
    }

    /// The GenAI signals on **`adam_service`'s own pipeline**: the guard's tracer provider (the
    /// request spans' provider, so a GenAI span is a child of the request span and has the same
    /// resource), the global meter (the one `adam_service::metrics` installed, beside
    /// `http_requests_total`) and the guard's logger provider. With no OTLP endpoint the tracer and
    /// the meter are no-ops and the logger is one that exports nothing.
    #[must_use]
    pub fn from_shared(guard: &adam_service::telemetry::TelemetryGuard) -> Self {
        use opentelemetry::logs::LoggerProvider as _;
        let logger = guard.logger_provider().map_or_else(
            || {
                SdkLoggerProvider::builder()
                    .build()
                    .logger("another-llm-gateway")
            },
            |provider| provider.logger("another-llm-gateway"),
        );
        Self::from_parts(
            guard.tracer_provider().tracer("another-llm-gateway"),
            &opentelemetry::global::meter("another-llm-gateway"),
            logger,
        )
    }

    fn from_parts(tracer: SdkTracer, meter: &Meter, logger: SdkLogger) -> Self {
        let m = meter.clone();
        let token_counter = |name: &'static str, description: &'static str| {
            m.u64_counter(name)
                .with_description(description)
                .with_unit("{token}")
                .build()
        };
        let token_histogram = |name: &'static str, description: &'static str| {
            m.u64_histogram(name)
                .with_description(description)
                .with_unit("{token}")
                .with_boundaries(TOKEN_BUCKETS.to_vec())
                .build()
        };
        let i = Instruments {
            client_duration: seconds(
                &m,
                "gen_ai.client.inference.duration",
                "GenAI client inference operation duration.",
                &DURATION_BUCKETS,
            ),
            client_first_chunk: seconds(
                &m,
                "gen_ai.client.inference.time_to_first_chunk",
                "Time from the start of a logical inference operation to the first chunk in its streaming response.",
                &DURATION_BUCKETS,
            ),
            input_tokens: token_counter(
                "gen_ai.client.inference.usage.input_tokens",
                "The number of input (prompt) tokens used, including cached tokens.",
            ),
            output_tokens: token_counter(
                "gen_ai.client.inference.usage.output_tokens",
                "The number of output (completion) tokens used, including reasoning tokens.",
            ),
            cache_read_tokens: token_counter(
                "gen_ai.client.inference.usage.cache_read.input_tokens",
                "The number of input tokens served from a provider-managed cache.",
            ),
            cache_creation_tokens: token_counter(
                "gen_ai.client.inference.usage.cache_creation.input_tokens",
                "The number of input tokens written to a provider-managed cache.",
            ),
            reasoning_tokens: token_counter(
                "gen_ai.client.inference.usage.reasoning.output_tokens",
                "The number of output tokens used for reasoning.",
            ),
            op_input_tokens: token_histogram(
                "gen_ai.client.inference.operation.input_tokens",
                "The number of input (prompt) tokens used per inference operation.",
            ),
            op_output_tokens: token_histogram(
                "gen_ai.client.inference.operation.output_tokens",
                "The number of output (completion) tokens used per inference operation.",
            ),
            server_duration: seconds(
                &m,
                "gen_ai.server.request.duration",
                "Generative AI server request duration such as time-to-last byte or last output token.",
                &DURATION_BUCKETS,
            ),
            server_first_token: seconds(
                &m,
                "gen_ai.server.time_to_first_token",
                "Time to generate first token for successful responses.",
                &TIME_TO_FIRST_TOKEN_BUCKETS,
            ),
            server_per_output_token: seconds(
                &m,
                "gen_ai.server.time_per_output_token",
                "Time per output token generated after the first token for successful responses.",
                &TIME_PER_OUTPUT_TOKEN_BUCKETS,
            ),
            usage_missing: m.u64_counter("llm_usage_missing_total").build(),
            usage_sink_failures: m.u64_counter("llm_usage_sink_failures_total").build(),
            response_store_failures: m.u64_counter("llm_response_store_failures_total").build(),
            response_upstream_delete_failures: m
                .u64_counter("llm_response_upstream_delete_failures_total")
                .build(),
            upstream_fallbacks: m.u64_counter("llm_upstream_fallbacks_total").build(),
            upstream_picks: m
                .u64_counter("llm_upstream_pick_total")
                .with_description("Calls of a model that several providers serve, by model, the provider picked and the rule that picked it (chain, cache_key, conversation or account).")
                .build(),
            budget_decisions: m.u64_counter("llm_budget_decisions_total").build(),
            rate_limited: m
                .u64_counter("llm_rate_limited_total")
                .with_description("Calls refused 429 by a model's rate limit, by model and scope (account or total).")
                .build(),
            debit_total: m
                .u64_counter("llm_debit_total")
                .with_description("Debits of metered calls toward adam-treasury, by outcome: recorded, replayed, refused (each refusal), spilled (written to the outbox), expired (given up after parkDays in the outbox) or dropped (given up without the outbox).")
                .build(),
            debit_retries: m
                .u64_counter("llm_debit_retries_total")
                .with_description("Sends of a debit repeated because adam-treasury did not answer.")
                .build(),
            debit_pending: m
                .i64_up_down_counter("llm_debit_pending")
                .with_description("Debits queued or being sent.")
                .build(),
            debit_outbox: m
                .u64_gauge("llm_debit_outbox")
                .with_description("Debits waiting in the outbox, by reason (dropped, refused, stopped). Every replica reports the same numbers.")
                .build(),
            reconcile_total: m
                .u64_counter("llm_reconcile_total")
                .with_description("Usage events the reconciler sent again to adam-treasury, by outcome: replayed (it had them), accepted (it had not: the debit was lost) or refused.")
                .build(),
            websocket_opened: m
                .u64_counter("llm_websocket_opened_total")
                .with_description("Responses WebSocket connections accepted.")
                .build(),
            websocket_closed: m
                .u64_counter("llm_websocket_closed_total")
                .with_description("Responses WebSocket connections ended, by reason (client, idle, lifetime, too_large, error).")
                .build(),
            websocket_frames_refused: m
                .u64_counter("llm_websocket_frames_refused_total")
                .with_description("Frames a Responses WebSocket connection refused, by reason (invalid_json, unknown_event_type, message_too_large, background_not_supported).")
                .build(),
            streams_active: m
                .i64_up_down_counter("llm_streams_active")
                .with_description("Compact answer streams open now.")
                .build(),
            flush_delay: seconds(
                &m,
                "llm_flush_delay_seconds",
                "How long after it was due a flush of the compact stream ran.",
                &FLUSH_DELAY_BUCKETS,
            ),
            flush_late: m
                .u64_counter("llm_flush_late_total")
                .with_description(
                    "Batches flushed more than 100 ms after they opened (twice the limit).",
                )
                .build(),
        };
        Self(Arc::new(Shared {
            tracer,
            logger,
            propagator: TraceContextPropagator::new(),
            i,
        }))
    }

    /// The logger the usage sink writes records with.
    pub(crate) fn logger(&self) -> &SdkLogger {
        &self.0.logger
    }

    /// A successful call that ended without a usage count: nothing can be priced from it. Watch this one.
    pub fn usage_missing(&self, model: &str) {
        self.0
            .i
            .usage_missing
            .add(1, &[KeyValue::new("model", model.to_owned())]);
    }

    /// A compact stream opened. It counts in `llm_streams_active` until the guard drops, wherever the
    /// stream ends: complete, cut, or abandoned by the caller.
    #[must_use]
    pub fn stream_started(&self) -> StreamGuard {
        self.0.i.streams_active.add(1, &[]);
        StreamGuard(self.clone())
    }

    /// A flush of the compact stream ran `lateness` after it was due; `late` when its batch had been open
    /// for more than twice the limit.
    pub fn flush(&self, lateness: std::time::Duration, late: bool) {
        self.0.i.flush_delay.record(lateness.as_secs_f64(), &[]);
        if late {
            self.0.i.flush_late.add(1, &[]);
        }
    }

    /// A WebSocket upstream refused the upgrade and the call went over SSE (`websocket_then_sse`).
    pub fn upstream_fallback(&self) {
        self.0.i.upstream_fallbacks.add(
            1,
            &[
                KeyValue::new("from", "websocket"),
                KeyValue::new("to", "sse"),
            ],
        );
    }

    /// A call of a model that several providers serve went to `provider`, by the rule `reason` (ADR-AG-0006). The labels
    /// are the catalogue's model id, the configured provider id and a fixed word: never the routing key.
    pub fn upstream_pick(&self, model: &str, provider: &str, reason: crate::routing::PickReason) {
        self.0.i.upstream_picks.add(
            1,
            &[
                KeyValue::new("model", model.to_owned()),
                KeyValue::new("provider", provider.to_owned()),
                KeyValue::new("reason", reason.as_str()),
            ],
        );
    }

    /// The usage sink did not keep an event.
    pub fn usage_sink_failure(&self) {
        self.0.i.usage_sink_failures.add(1, &[]);
    }

    /// A debit's outcome: `recorded`, `replayed`, `refused`, `spilled`, `expired` or `dropped`.
    pub fn debit_outcome(&self, outcome: &'static str) {
        self.0
            .i
            .debit_total
            .add(1, &[KeyValue::new("outcome", outcome)]);
    }

    /// `count` events of the reconciler (ADR-AG-0008) had this outcome: `replayed`, `accepted` or `refused`.
    pub fn reconcile_outcome(&self, outcome: &'static str, count: u64) {
        self.0
            .i
            .reconcile_total
            .add(count, &[KeyValue::new("outcome", outcome)]);
    }

    /// A debit is sent again.
    pub fn debit_retry(&self) {
        self.0.i.debit_retries.add(1, &[]);
    }

    /// The queue of debits grew (`1`) or shrank (`-1`).
    pub fn debit_pending(&self, delta: i64) {
        self.0.i.debit_pending.add(delta, &[]);
    }

    /// How many debits wait in the outbox for `reason` (`dropped`, `refused`, `stopped`).
    pub fn debit_outbox(&self, reason: &'static str, waiting: u64) {
        self.0
            .i
            .debit_outbox
            .record(waiting, &[KeyValue::new("reason", reason)]);
    }

    /// The response store failed an `operation` (`put`, `get`, `delete`): a write is a warning and this count, never a
    /// failed call (ADR-AG-0001).
    pub fn response_store_failure(&self, operation: &'static str) {
        self.0
            .i
            .response_store_failures
            .add(1, &[KeyValue::new("operation", operation)]);
    }

    /// The best-effort `DELETE` of a stored response upstream failed (ADR-AG-0001).
    pub fn response_upstream_delete_failure(&self) {
        self.0.i.response_upstream_delete_failures.add(1, &[]);
    }

    /// A balance check, in `mode` (`enforce`), with its `decision` (`allowed`, `exhausted`, `unknown`).
    pub fn budget_decision(&self, mode: &'static str, decision: &'static str) {
        self.0.i.budget_decisions.add(
            1,
            &[
                KeyValue::new("mode", mode),
                KeyValue::new("decision", decision),
            ],
        );
    }

    /// A call was refused by `model`'s rate limit. `scope` is `account` or `total`; no account is ever a label.
    pub fn rate_limited(&self, model: &str, scope: &'static str) {
        self.0.i.rate_limited.add(
            1,
            &[
                KeyValue::new("model", model.to_owned()),
                KeyValue::new("scope", scope),
            ],
        );
    }

    /// A Responses WebSocket connection was accepted (ADR-AG-0002).
    pub fn websocket_opened(&self) {
        self.0.i.websocket_opened.add(1, &[]);
    }

    /// A Responses WebSocket connection ended. `reason` is a fixed word, never a value of the connection.
    pub fn websocket_closed(&self, reason: &'static str) {
        self.0
            .i
            .websocket_closed
            .add(1, &[KeyValue::new("reason", reason)]);
    }

    /// A Responses WebSocket connection refused a frame. `reason` is a fixed word; the frame is never recorded.
    pub fn websocket_frame_refused(&self, reason: &'static str) {
        self.0
            .i
            .websocket_frames_refused
            .add(1, &[KeyValue::new("reason", reason)]);
    }

    /// A request has arrived. The request span (`adam_service::telemetry::RequestSpan`, which took
    /// the caller's `traceparent`) is the parent of the inference span; when no such span is current
    /// (a test, or no subscriber), the caller's `traceparent` header is the parent.
    #[must_use]
    pub fn begin(&self, headers: &HeaderMap, wire: Wire) -> CallObs {
        use tracing_opentelemetry::OpenTelemetrySpanExt as _;
        let current = tracing::Span::current().context();
        let parent = if current.span().span_context().is_valid() {
            current
        } else {
            self.0.propagator.extract(&HeaderExtractor(headers))
        };
        CallObs {
            call: Some(Box::new(Call {
                telemetry: self.clone(),
                started: Instant::now(),
                wire,
                parent,
                client: None,
                first_chunk: None,
            })),
        }
    }
}

struct HeaderExtractor<'a>(&'a HeaderMap);

impl Extractor for HeaderExtractor<'_> {
    fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key).and_then(|value| value.to_str().ok())
    }

    fn keys(&self) -> Vec<&str> {
        self.0.keys().map(HeaderName::as_str).collect()
    }
}

struct HeaderInjector(Vec<(HeaderName, HeaderValue)>);

impl Injector for HeaderInjector {
    fn set(&mut self, key: &str, value: String) {
        if let (Ok(name), Ok(value)) = (HeaderName::try_from(key), HeaderValue::from_str(&value)) {
            self.0.push((name, value));
        }
    }
}

/// What a call to a provider is, for its span and its metrics.
pub struct InferenceTarget<'a> {
    /// The provider's telemetry name and address.
    pub provider: &'a ProviderTarget,
    /// The model entry the caller asked for.
    pub entry: &'a ModelEntry,
}

struct Client {
    cx: Context,
    provider: ProviderTarget,
    catalogue_id: String,
    provider_model: String,
    modality_in: &'static str,
    modality_out: &'static str,
    stream: bool,
    started: Instant,
    transport: UpstreamTransport,
}

struct Call {
    telemetry: Telemetry,
    started: Instant,
    wire: Wire,
    parent: Context,
    client: Option<Client>,
    first_chunk: Option<Instant>,
}

/// One call's telemetry, from arrival to the last byte. Ends its spans when [`CallObs::finish`] is
/// called, or when it is dropped (a call that vanished is still closed).
#[derive(Default)]
pub struct CallObs {
    call: Option<Box<Call>>,
}

/// How a call ended.
#[derive(Clone, Debug, Default)]
pub struct Outcome {
    /// The status the caller saw (or the provider's, for a call that was cut off).
    pub status: u16,
    /// A low-cardinality word when it ended in an error (`error.type`).
    pub error_type: Option<String>,
    /// What the answer said about itself.
    pub meta: ResponseMeta,
}

fn modality(modalities: &[String]) -> &'static str {
    if modalities.len() == 1 && modalities[0] == "text" {
        "text"
    } else {
        "unknown"
    }
}

fn text(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|v| !v.is_empty() && v.len() <= 128)
        .map(str::to_owned)
}

/// The request's settings as GenAI attributes. **Settings only**: no message, no instruction, no tool
/// definition, no `user` field is read, so none can reach a span.
fn request_attributes(request: &Value) -> Vec<KeyValue> {
    let mut out = Vec::new();
    let int = |key: &str| request.get(key).and_then(Value::as_i64);
    let double = |key: &str| request.get(key).and_then(Value::as_f64);
    if let Some(max) = int("max_tokens")
        .or_else(|| int("max_completion_tokens"))
        .or_else(|| int("max_output_tokens"))
    {
        out.push(KeyValue::new("gen_ai.request.max_tokens", max));
    }
    for (field, key) in [
        ("temperature", "gen_ai.request.temperature"),
        ("top_p", "gen_ai.request.top_p"),
        ("frequency_penalty", "gen_ai.request.frequency_penalty"),
        ("presence_penalty", "gen_ai.request.presence_penalty"),
    ] {
        if let Some(value) = double(field) {
            out.push(KeyValue::new(key, value));
        }
    }
    if let Some(top_k) = int("top_k") {
        out.push(KeyValue::new("gen_ai.request.top_k", top_k));
    }
    if let Some(seed) = int("seed") {
        out.push(KeyValue::new("gen_ai.request.seed", seed));
    }
    if let Some(n) = int("n").filter(|n| *n != 1) {
        out.push(KeyValue::new("gen_ai.request.choice.count", n));
    }
    if let Some(stream) = request.get("stream").and_then(Value::as_bool) {
        out.push(KeyValue::new("gen_ai.request.stream", stream));
    }
    if let Some(tier) = text(request, "service_tier") {
        out.push(KeyValue::new("gen_ai.request.service_tier", tier));
    }
    if let Some(level) = text(request, "reasoning_effort")
        .or_else(|| request.get("reasoning").and_then(|r| text(r, "effort")))
    {
        out.push(KeyValue::new("gen_ai.request.reasoning.level", level));
    }
    if let Some(previous) = text(request, "previous_response_id") {
        out.push(KeyValue::new(
            "gen_ai.request.previous_response.id",
            previous,
        ));
    }
    let conversation = request
        .get("conversation")
        .and_then(|c| c.as_str().map(str::to_owned).or_else(|| text(c, "id")))
        .filter(|c| !c.is_empty() && c.len() <= 128);
    if let Some(conversation) = conversation {
        out.push(KeyValue::new("gen_ai.conversation.id", conversation));
    }
    let stops: Vec<String> = match request.get("stop") {
        Some(Value::String(one)) => vec![one.clone()],
        Some(Value::Array(many)) => many
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect(),
        _ => Vec::new(),
    };
    let stops: Vec<opentelemetry::StringValue> = stops
        .into_iter()
        .take(8)
        .filter(|s| s.len() <= 64)
        .map(Into::into)
        .collect();
    if !stops.is_empty() {
        out.push(KeyValue::new(
            "gen_ai.request.stop_sequences",
            opentelemetry::Value::Array(stops.into()),
        ));
    }
    out
}

impl CallObs {
    /// The caller's request is understood and a provider is chosen: the `CLIENT` span. Returns the
    /// headers (`traceparent`, `tracestate`) that make the provider's own spans children of it.
    pub fn inference(
        &mut self,
        target: &InferenceTarget<'_>,
        request: &Value,
    ) -> Vec<(HeaderName, HeaderValue)> {
        let Some(call) = self.call.as_mut() else {
            return Vec::new();
        };
        let operation = call.wire.genai_operation();
        let provider_model = target.entry.provider_model.clone();
        let mut attributes = vec![
            KeyValue::new("gen_ai.operation.name", operation),
            KeyValue::new("gen_ai.provider.name", target.provider.name.clone()),
            KeyValue::new("gen_ai.request.model", provider_model.clone()),
            KeyValue::new("server.address", target.provider.address.clone()),
            KeyValue::new("server.port", i64::from(target.provider.port)),
            KeyValue::new("openai.api.type", call.wire.openai_api_type()),
            // Not a convention: the name the caller used, which differs from the provider's.
            KeyValue::new("another.llm.model", target.entry.id.clone()),
        ];
        attributes.extend(request_attributes(request));
        let span = call
            .telemetry
            .0
            .tracer
            .span_builder(format!("{operation} {provider_model}"))
            .with_kind(SpanKind::Client)
            .with_attributes(attributes)
            .start_with_context(&call.telemetry.0.tracer, &call.parent);
        let cx = call.parent.with_span(span);
        let mut headers = HeaderInjector(Vec::new());
        call.telemetry
            .0
            .propagator
            .inject_context(&cx, &mut headers);
        call.client = Some(Client {
            cx,
            provider: target.provider.clone(),
            catalogue_id: target.entry.id.clone(),
            provider_model,
            modality_in: modality(&target.entry.input_modalities),
            modality_out: modality(&target.entry.output_modalities),
            stream: request.get("stream").and_then(Value::as_bool) == Some(true),
            started: Instant::now(),
            transport: target.provider.transport,
        });
        headers.0
    }

    /// The transport that answered, when it is not the one the provider's configuration tried first.
    pub fn transport(&mut self, transport: UpstreamTransport) {
        if let Some(client) = self.call.as_mut().and_then(|c| c.client.as_mut()) {
            client.transport = transport;
        }
    }

    /// The first chunk of a streamed answer reached the caller's side.
    pub fn first_chunk(&mut self) {
        if let Some(call) = self.call.as_mut() {
            call.first_chunk.get_or_insert_with(Instant::now);
        }
    }

    /// The trace and span ids of the call, to join a usage record to its trace.
    #[must_use]
    pub fn trace_ids(&self) -> Option<(String, String)> {
        let call = self.call.as_ref()?;
        let cx = call.client.as_ref().map_or(&call.parent, |c| &c.cx);
        let span = cx.span();
        let context = span.span_context();
        context.is_valid().then(|| {
            (
                context.trace_id().to_string(),
                context.span_id().to_string(),
            )
        })
    }

    /// Milliseconds since the request arrived, and to the first chunk of a streamed answer.
    #[must_use]
    pub fn timings(&self) -> (u64, Option<u64>) {
        let Some(call) = self.call.as_ref() else {
            return (0, None);
        };
        let ms = |d: Duration| u64::try_from(d.as_millis()).unwrap_or(u64::MAX);
        (
            ms(call.started.elapsed()),
            call.first_chunk.map(|t| ms(t.duration_since(call.started))),
        )
    }

    /// End the call: close the inference span and record the metrics.
    pub fn finish(mut self, outcome: &Outcome) {
        if let Some(call) = self.call.take() {
            call.end(outcome);
        }
    }
}

impl Drop for CallObs {
    fn drop(&mut self) {
        if let Some(call) = self.call.take() {
            call.end(&Outcome {
                status: 499,
                error_type: Some("cancelled".to_owned()),
                meta: ResponseMeta::default(),
            });
        }
    }
}

fn to_i64(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

impl Call {
    fn end(self, outcome: &Outcome) {
        let i = &self.telemetry.0.i;
        let operation = self.wire.genai_operation();
        let elapsed = self.started.elapsed().as_secs_f64();
        let error = outcome
            .error_type
            .clone()
            .or_else(|| (outcome.status >= 400).then(|| outcome.status.to_string()));
        if let Some(client) = &self.client {
            let span = client.cx.span();
            let meta = &outcome.meta;
            if let Some(id) = &meta.id {
                span.set_attribute(KeyValue::new("gen_ai.response.id", id.clone()));
            }
            if let Some(model) = &meta.model {
                span.set_attribute(KeyValue::new("gen_ai.response.model", model.clone()));
            }
            if let Some(tier) = &meta.service_tier {
                span.set_attribute(KeyValue::new("gen_ai.response.service_tier", tier.clone()));
            }
            if !meta.finish_reasons.is_empty() {
                let reasons: Vec<opentelemetry::StringValue> = meta
                    .finish_reasons
                    .iter()
                    .cloned()
                    .map(Into::into)
                    .collect();
                span.set_attribute(KeyValue::new(
                    "gen_ai.response.finish_reasons",
                    opentelemetry::Value::Array(reasons.into()),
                ));
            }
            let ttfc = self
                .first_chunk
                .filter(|_| client.stream)
                .map(|t| t.duration_since(client.started));
            if let Some(ttfc) = ttfc {
                span.set_attribute(KeyValue::new(
                    "gen_ai.response.time_to_first_chunk",
                    ttfc.as_secs_f64(),
                ));
            }
            if let Some(usage) = &meta.usage {
                span.set_attribute(KeyValue::new(
                    "gen_ai.usage.input_tokens",
                    to_i64(usage.input_tokens),
                ));
                span.set_attribute(KeyValue::new(
                    "gen_ai.usage.output_tokens",
                    to_i64(usage.output_tokens),
                ));
                if usage.cached_tokens > 0 {
                    span.set_attribute(KeyValue::new(
                        "gen_ai.usage.cache_read.input_tokens",
                        to_i64(usage.cached_tokens),
                    ));
                }
                if usage.cache_write_tokens > 0 {
                    span.set_attribute(KeyValue::new(
                        "gen_ai.usage.cache_creation.input_tokens",
                        to_i64(usage.cache_write_tokens),
                    ));
                }
                if let Some(reasoning) = usage.reasoning_tokens.filter(|r| *r > 0) {
                    span.set_attribute(KeyValue::new(
                        "gen_ai.usage.reasoning.output_tokens",
                        to_i64(reasoning),
                    ));
                }
            }
            span.set_attribute(KeyValue::new(
                "http.response.status_code",
                i64::from(outcome.status),
            ));
            span.set_attribute(KeyValue::new(
                "another.llm.upstream.transport",
                client.transport.as_str(),
            ));
            if let Some(error) = &error {
                span.set_attribute(KeyValue::new("error.type", error.clone()));
                span.set_status(Status::error(error.clone()));
            }

            // Metric attributes: the model fields follow the role of the signal.
            let common = |model: &str| {
                let mut attributes = vec![
                    KeyValue::new("gen_ai.operation.name", operation),
                    KeyValue::new("gen_ai.provider.name", client.provider.name.clone()),
                    KeyValue::new("gen_ai.request.model", model.to_owned()),
                    KeyValue::new("server.address", client.provider.address.clone()),
                    KeyValue::new("server.port", i64::from(client.provider.port)),
                    KeyValue::new("another.llm.upstream.transport", client.transport.as_str()),
                ];
                if let Some(response_model) = &meta.model {
                    attributes.push(KeyValue::new(
                        "gen_ai.response.model",
                        response_model.clone(),
                    ));
                }
                if let Some(error) = &error {
                    attributes.push(KeyValue::new("error.type", error.clone()));
                }
                attributes
            };
            let as_client = common(&client.provider_model);
            i.client_duration
                .record(client.started.elapsed().as_secs_f64(), &as_client);
            if let Some(ttfc) = ttfc {
                i.client_first_chunk.record(ttfc.as_secs_f64(), &as_client);
            }
            if let Some(usage) = &meta.usage {
                let with_modality = |modality: &'static str| {
                    let mut attributes = as_client.clone();
                    attributes.push(KeyValue::new("gen_ai.token.modality", modality));
                    attributes
                };
                i.input_tokens
                    .add(usage.input_tokens, &with_modality(client.modality_in));
                i.output_tokens
                    .add(usage.output_tokens, &with_modality(client.modality_out));
                if usage.cached_tokens > 0 {
                    i.cache_read_tokens
                        .add(usage.cached_tokens, &with_modality(client.modality_in));
                }
                if usage.cache_write_tokens > 0 {
                    i.cache_creation_tokens
                        .add(usage.cache_write_tokens, &with_modality(client.modality_in));
                }
                if let Some(reasoning) = usage.reasoning_tokens.filter(|r| *r > 0) {
                    i.reasoning_tokens
                        .add(reasoning, &with_modality(client.modality_out));
                }
                i.op_input_tokens.record(usage.input_tokens, &as_client);
                i.op_output_tokens.record(usage.output_tokens, &as_client);
            }

            // The model-server view of the same call, under the name the caller used.
            let as_server = common(&client.catalogue_id);
            i.server_duration.record(elapsed, &as_server);
            if outcome.status < 400
                && client.stream
                && let Some(first) = self.first_chunk
            {
                let to_first = first.duration_since(self.started).as_secs_f64();
                i.server_first_token.record(to_first, &as_server);
                if let Some(usage) = meta.usage.as_ref().filter(|u| u.output_tokens > 1) {
                    let after = (elapsed - to_first).max(0.0);
                    // The one float division in the crate: a latency, never money.
                    #[allow(clippy::cast_precision_loss)]
                    i.server_per_output_token
                        .record(after / (usage.output_tokens - 1) as f64, &as_server);
                }
            }
            span.end();
        }
    }
}
