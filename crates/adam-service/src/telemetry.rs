//! `tracing`, plus OpenTelemetry when asked for.
//!
//! Logs always go to stdout (JSON unless `telemetry.logFormat` is `text`; `telemetry.logFilter`
//! filters; `RUST_LOG`, when set, takes precedence over it, see [`choose_filter`]). Spans, metrics and logs are exported over OTLP/HTTP only when `telemetry.otlpEndpoint` is set ([`crate::metrics`] for the metrics side), so a
//! developer's `cargo run` and every test stay free of a collector, and a deployment turns all
//! three signals on with one value. The OTLP log layer sits inside the same filters as the stdout
//! line, so the two carry the same events and fields. The Alloy collector's OTLP receiver is the
//! intended target
//!
//! Incoming `traceparent` headers become the parent of the request span ([`RequestSpan`]), so a
//! call that enters at the Another App BFF is one trace across the services behind it.
//!
//! # What may be recorded
//!
//! Logs and traces never carry tokens, codes, phone numbers, email addresses or payment data
//! (architecture section 8.3, ADR-0025). Three things hold that line:
//!
//! - **The request span** ([`request_tracing`]) records the method, the route *template* the
//!   router matched (`/login/email/link`, never `/login/email/link?state=…&token=…`), the RPC
//!   operation and the status. Never the URI, a query string, a header or a body.
//! - **Every field name is on [`ALLOWED_FIELDS`].** A test (`tests/fields.rs`) reads every
//!   `tracing` macro in the workspace and refuses a field that is not, and the redaction tests
//!   (`testing::capture_telemetry`) refuse one at run time. Adding a field is a reviewed change to
//!   that list, not a side effect of a log line.
//! - **Other libraries are held to what they say at INFO** ([`redaction_filter`], which `RUST_LOG`
//!   cannot widen): their spans are dropped, because their fields are the arguments of the
//!   functions they wrap, which can be codes and tokens; their DEBUG and TRACE events are dropped,
//!   because those carry whatever the library is handling (a header, a frame, a bound value). Their
//!   INFO, WARN and ERROR events are kept, their fields unreviewed: a library that names a secret
//!   at INFO goes on the list below WARN, as authkestra did.

use std::time::{Duration, Instant};

use axum::{
    extract::{MatchedPath, Request},
    http::Response as HttpResponse,
    middleware::Next,
    response::Response,
};
use opentelemetry::{
    KeyValue,
    propagation::{Extractor, TextMapPropagator},
    trace::TracerProvider as _,
};
use opentelemetry_otlp::{WithExportConfig as _, WithHttpConfig as _};
use opentelemetry_sdk::logs::SdkLoggerProvider;
use opentelemetry_sdk::{Resource, propagation::TraceContextPropagator, trace::SdkTracerProvider};
use tower_http::{
    classify::{ServerErrorsAsFailures, ServerErrorsFailureClass, SharedClassifier},
    trace::{MakeSpan, OnFailure, OnResponse, TraceLayer},
};
use tracing::Span;
use tracing_subscriber::{
    EnvFilter, Registry, layer::SubscriberExt as _, util::SubscriberInitExt as _,
};

use crate::metrics::{self, MetricsGuard};

/// The log filter when neither `RUST_LOG` nor `telemetry.logFilter` is set.
pub const DEFAULT_FILTER: &str = "info,tower_http=info";

/// Every field name a log line or a span in this workspace may carry.
///
/// A name is here because its *values* are safe to keep in a log store for years: ids, counts,
/// amounts, statuses, enum-like kinds, configured URLs. A value that can hold a person's data or a
/// credential (a token, a code, an email, a phone number, a request body) has no name here, so it
/// cannot be logged under any name; a new field is a change to this list and its review. `error`
/// is the one judgement call: an error's text must be built from safe parts, which the redaction
/// tests check where an error can carry a provider's words (vpay's, an SMTP server's).
pub const ALLOWED_FIELDS: &[&str] = &[
    // The request span and its end (this module).
    "http.request.method",
    "http.route",
    "http.response.status_code",
    "rpc.method",
    "latency_ms",
    // The edge (ADR-0068): a route's and an upstream's name are words the operator wrote in the configuration file, and a refusal's
    // reason is one of a closed set (`another_edge::error::Reason`); none is ever a path, a key id or a person.
    "route",
    "reason",
    "upstream",
    // The model gateway's provider id (ADR-0058): the name a provider has in the gateway's configuration file (`deepinfra`,
    // `openai`), never a URL, a key or a model's answer.
    "provider",
    // A model provider's own refusal (the model gateway, `upstream_failure.rs`): the HTTP status it answered and the length of its
    // body in bytes. Numbers only; the provider's text is never logged.
    "upstream_status",
    "body_bytes",
    // The same refusal's own `error.message`, for the log (`upstream_failure.rs`, `log_message`): cut to 200 characters, and every
    // word with a digit, an `@`, a `:` or a `/` (a token, an id, a phone number, an address, a URL) is replaced by `[cut]`, so a
    // value that is a token, a code, a phone number or an email cannot reach it. It can still hold a plain word of the request
    // that the provider quotes: a reviewed trade the owner asked for (2026-12-06), to tell one refusal from another.
    "provider_message",
    // A person's file toward a provider (the model gateway, `input_files.rs`, ADR-AG-0009): its size in bytes and the outcome, one of
    // `native`, `text`, `image`, `refused` (a fixed set). Never an id, a name, bytes or text.
    "file_bytes",
    "file_outcome",
    // The identifiers of that refusal's `error` object (`error.type`, `error.code`, `error.param`): each kept only when it is at most
    // 64 characters of ASCII letters, digits, `_`, `-`, `.`, `[` and `]` (a number as its digits), else logged as empty. They
    // cannot hold a sentence, so they cannot quote a prompt.
    "error_type",
    "error_code",
    "error_param",
    // The provider's reason and body, ONLY at DEBUG and TRACE under the target `adam_gateway::upstream`, off by default
    // (`RUST_LOG=info,adam_gateway::upstream=debug`). They may quote the prompt or the model's output: an operator turns them on
    // for a diagnosis and off after. `provider_reason` is the cleaned, cut `error.message`; `provider_body` is the body cut to
    // 4096 bytes.
    "provider_reason",
    "provider_body",
    // The gateway's balance check against adam-treasury (ADR-0058 slice 3): `check` is adam-treasury's fixed refusal word
    // (`balance`, `debt_limit`, `member_cap`, `unknown_account`), `class` the client's error class word, `timeout_ms`
    // the configured limit. None is an amount, an id or anything a caller sent.
    "check",
    "class",
    "timeout_ms",
    // A WebSocket's close code (the edge, ADR-0068): a number the edge chose from a closed set (1000, 1001, 1003, 1008, 1009,
    // 1011, 1013), never one the client sent.
    "close_code",
    // Lifecycle.
    "addr",
    "applied",
    "clients",
    "configured",
    "current",
    "failed",
    "issuer",
    // The audience a token or a signed call must name (the model gateway's `identity.signedAgents`, ADR-0058): a word or a URL
    // from the configuration file, like `issuer`, never a caller's.
    "audience",
    // The model gateway's per-model limit window (`limits.windowSecs`): a configured number of seconds.
    "window_secs",
    "keys",
    // A signing key's `kid` and the active one (the identity provider, ADR-0059): public labels from the configuration file.
    "kid",
    "active",
    // The name of the rule adam-treasury refused a call by (`unknown_currency`): a fixed word of `[a-z0-9_]`, at most 40
    // characters, cut from the start of its message by `adam_billing::rule_of`; the rest of the text is never logged (ADR-0063).
    "rule",
    // The model gateway's balance check against adam-treasury (ADR-0058 slice 3): `check` is the fixed word adam-treasury refused
    // a spend by (`balance`, `debt_limit`, `member_cap`, `unknown_account`), never an amount or an id; `class` is the word of
    // an error class (`adam_billing`'s `ErrorClass::word`); `timeout_ms` is the configured timeout, a number.
    "check",
    "class",
    "timeout_ms",
    "token_endpoint",
    // Where a service posts its token request: token_endpoint re-rooted on its IdP address.
    "posting_to",
    "url",
    "error",
    // Money and its ids.
    "account_id",
    // An allowance's month, `YYYY-MM` (another-ledger's openAccount).
    "allowance_period",
    "amount_micro",
    "booked",
    "debt_micro",
    "entry_id",
    "event_id",
    "external_ref",
    "from",
    "intent_id",
    "kind",
    "legal_entity",
    "number",
    "order_id",
    // An organisation invitation's CUID2 id (the identity provider): the row, never the token it
    // mailed (only that token's SHA-256 is stored) and never the address it names.
    "invitation_id",
    // The ISO 4217 code of an account's currency (configuration, never a payer's).
    "currency",
    "rate",
    "repaid_micro",
    "replayed",
    "refund_id",
    "settled_through",
    "spent_micro",
    "status",
    "year",
    // Daily reconciliation (commerce).
    "run_id",
    "run_date",
    "mismatches",
    "unresolved",
    // Device grant (the identity provider). Each name says what it holds, because the list is checked by
    // name across the workspace: a generic name would allow more than this use.
    "client_id",
    "codes_purged",
    "device_approved",
    "expires_in",
    // A client's address, on a refusal for abuse only (a rate limit), where an operator needs it;
    // never on an ordinary request (ADR-0025).
    "refused_ip",
    // The identity provider opening new accounts in the ledger: how many are still waiting, and how
    // many passes one has waited through.
    "accounts_waiting",
    "ledger_attempts",
    // An operator's ledger correction (another-ledger's correct): the pool it moved, one of
    // `allowance` / `granted` / `paid`, and the lot it moved, an `ent_…` entry id.
    "pool",
    "lot_id",
    // Usage Costs (another-ledger's applyUsage, ADR-0044): a batch's counts of events applied
    // before and the micro-USD it debited, and the applied ids the daily cleanup forgot. Numbers
    // only.
    "already_applied",
    "debited_micro",
    "applied_ids_forgotten",
    // An invitation whose e-mail the mailer refused (the identity provider's `inviteOrganisationMember`):
    // the `inv_…` row id only. The e-mail it was for and the token it carried are never logged,
    // which is why the name is not the generic `invitation`.
    "invitation_id",
    // The model gateway (adam-gateway, ADR-0058). A catalogue id (a finite set the
    // configuration fixes, never the name a caller typed), the wire a call used, and what the budget
    // gate decided. Never a prompt, a key, or a provider's words.
    "model",
    "wire",
    "decision",
    // A live dictation session's end (the model gateway, `speech_stream.rs`): how many segments it closed and how many seconds it
    // was billed. Two counts. Never audio, a word of the text, or a person's id; the reason it ended is `reason`, from a fixed set.
    "segments",
    "billed_seconds",
    // The model gateway's signed agent calls (ADR-0058): the thread and the message a person's signed prompt names, ids the
    // gateway reads only when they are at most 128 characters of `A-Z a-z 0-9 _ . : @ -`; never the prompt's words.
    "thread_id",
    "message_id",
];

/// Whether `name` may be a field of a log line or span (see [`ALLOWED_FIELDS`]).
#[must_use]
pub fn is_allowed_field(name: &str) -> bool {
    ALLOWED_FIELDS.contains(&name)
}

/// The crates whose spans and events are this workspace's own: their fields are on
/// [`ALLOWED_FIELDS`].
pub const OUR_TARGETS: [&str; 2] = ["adam_service", "adam_gateway"];

/// Libraries whose spans may be recorded, because their fields were read and are safe: cratestack
/// names the route, the procedure and the operation, never an argument.
const REVIEWED_SPAN_TARGETS: [&str; 1] = ["cratestack"];

/// Libraries whose events are recorded only at WARN and above (every other library's at INFO and
/// above): at INFO, authkestra names session ids (`successfully extracted AuthSession`).
const QUIET_BELOW_WARN: [&str; 1] = ["authkestra"];

fn crate_of(target: &str) -> &str {
    target.split("::").next().unwrap_or(target)
}

/// Whether `target`'s crate is one of `prefixes`, or one whose name starts with it and a `_`
/// (`authkestra_op` is `authkestra`'s). The comparison allocates nothing: this runs inside the
/// filter that judges **every** event and span, so a `format!` here is a `String` per event.
fn starts_like(target: &str, prefixes: &[&str]) -> bool {
    let krate = crate_of(target);
    prefixes.iter().any(|prefix| {
        krate == *prefix
            || (krate.starts_with(prefix) && krate.as_bytes().get(prefix.len()) == Some(&b'_'))
    })
}

/// Whether a span or event may be recorded at all, whatever `RUST_LOG` says.
///
/// A library's span records the arguments of the function it wraps, and `#[tracing::instrument]`
/// opens it at INFO: authkestra's token store opens `consume_code{code=…}`,
/// `consume_token{token=…}` and `get_by_user_code{user_code=…}` on every sign-in, with the
/// authorization code, the refresh token and the device code as fields, and every log line inside
/// them repeats those fields (S1-25 found it). So a span is recorded only if it is ours or a
/// reviewed library's; every other library's span is dropped (the events inside it are still
/// recorded, under our request span). Another library's events are kept at INFO and above, whatever
/// `RUST_LOG` says (hyper, h2, reqwest and sqlx say what they carry at DEBUG and TRACE); and
/// authkestra's only at WARN and above.
#[must_use]
pub fn recordable(metadata: &tracing::Metadata<'_>) -> bool {
    let target = metadata.target();
    if starts_like(target, &OUR_TARGETS) {
        return true;
    }
    if metadata.is_span() {
        return starts_like(target, &REVIEWED_SPAN_TARGETS);
    }
    if starts_like(target, &QUIET_BELOW_WARN) {
        return *metadata.level() <= tracing::Level::WARN;
    }
    *metadata.level() <= tracing::Level::INFO
}

/// [`recordable`] as a filter layer: added to a subscriber, nothing it refuses is recorded, by any
/// layer, at any `RUST_LOG`.
#[must_use]
pub fn redaction_filter() -> tracing_subscriber::filter::FilterFn<fn(&tracing::Metadata<'_>) -> bool>
{
    tracing_subscriber::filter::filter_fn(recordable as fn(&tracing::Metadata<'_>) -> bool)
}

/// The request-tracing layer every service serves behind (see the module docs).
pub type RequestTracing = TraceLayer<
    SharedClassifier<ServerErrorsAsFailures>,
    RequestSpan,
    (),
    RequestDone,
    (),
    (),
    RequestFailed,
>;

/// One span per request, with nothing a request carries but its method, route and status.
#[must_use]
pub fn request_tracing() -> RequestTracing {
    TraceLayer::new_for_http()
        .make_span_with(RequestSpan)
        .on_request(())
        .on_response(RequestDone)
        .on_body_chunk(())
        .on_eos(())
        .on_failure(RequestFailed)
}

/// Makes the request span: `http.request.method`, `http.route` (the router's template, or
/// `unmatched`), `rpc.method` when the route is the RPC one (`/rpc/{op_id}`), and
/// `http.response.status_code` once known.
/// Probes (`/healthz*`) get no span: a kubelet asking every few seconds is not a trace.
#[derive(Debug, Clone, Copy, Default)]
pub struct RequestSpan;

impl<B> MakeSpan<B> for RequestSpan {
    fn make_span(&mut self, request: &axum::http::Request<B>) -> Span {
        let route = request
            .extensions()
            .get::<MatchedPath>()
            .map_or("unmatched", MatchedPath::as_str);
        if route.starts_with("/healthz") {
            return Span::none();
        }
        // The caller's context has to be **current while the span is built**: the
        // tracing-opentelemetry layer chooses a contextual span's parent with
        // `OtelContext::current()` inside `on_new_span`, which runs inside `info_span!`. Setting the
        // parent afterwards — which is what the middleware used to do — is too late for the trace
        // id, and the request started a new trace. The guard is synchronous, so its
        // `!Send` type never crosses an await; that is exactly the constraint that keeps it out of
        // a middleware.
        let parent = TraceContextPropagator::new().extract(&HeaderExtractor(request.headers()));
        let _attached = parent.attach();
        let span = tracing::info_span!(
            "request",
            http.request.method = %request.method(),
            http.route = route,
            rpc.method = tracing::field::Empty,
            http.response.status_code = tracing::field::Empty,
        );
        if let Some(op) = rpc_method(route, request.uri().path()) {
            span.record("rpc.method", op);
        }
        span
    }
}

/// The operation of an RPC call (`/rpc/procedure.createOrder` → `procedure.createOrder`): only
/// when the router matched the RPC route (`route` ends in `/rpc/{…}`, one parameter), so an
/// unmatched path that merely contains `/rpc/` records nothing; and only when it looks like a name
/// from a schema.
fn rpc_method<'a>(route: &str, path: &'a str) -> Option<&'a str> {
    let template = route.rsplit_once("/rpc/")?.1;
    let is_rpc_route = template.len() > 2
        && template.starts_with('{')
        && template.ends_with('}')
        && !template.contains('/');
    if !is_rpc_route {
        return None;
    }
    let op = path.rsplit_once("/rpc/")?.1;
    let looks_like_an_op = !op.is_empty()
        && op.len() <= 80
        && op
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'.' || byte == b'_');
    looks_like_an_op.then_some(op)
}

/// Records the status on the request span, and logs the end of the request at DEBUG.
#[derive(Debug, Clone, Copy, Default)]
pub struct RequestDone;

impl<B> OnResponse<B> for RequestDone {
    fn on_response(self, response: &HttpResponse<B>, latency: Duration, span: &Span) {
        span.record("http.response.status_code", response.status().as_u16());
        tracing::debug!(latency_ms = millis(latency), "request finished");
    }
}

/// Logs a server error (5xx, or a failure before any response) with its status only.
#[derive(Debug, Clone, Copy, Default)]
pub struct RequestFailed;

impl OnFailure<ServerErrorsFailureClass> for RequestFailed {
    fn on_failure(&mut self, failure: ServerErrorsFailureClass, latency: Duration, _span: &Span) {
        match failure {
            ServerErrorsFailureClass::StatusCode(status) => tracing::warn!(
                http.response.status_code = status.as_u16(),
                latency_ms = millis(latency),
                "request failed"
            ),
            ServerErrorsFailureClass::Error(_) => {
                tracing::warn!(
                    latency_ms = millis(latency),
                    "request failed before a response"
                );
            }
        }
    }
}

fn millis(latency: Duration) -> u64 {
    u64::try_from(latency.as_millis()).unwrap_or(u64::MAX)
}

/// Holds the OTLP pipelines open; dropping it flushes buffered spans and metrics. Keep it alive
/// in `main`.
#[must_use = "dropping the guard immediately flushes and stops span and metric export"]
pub struct TelemetryGuard {
    provider: SdkTracerProvider,
    /// Whether spans are exported. Spans exist either way: the propagator and the bridge are what
    /// make a trace continue across a call boundary, and a service propagates with no collector.
    exporting: bool,
    /// Held for its `Drop`, which flushes the log pipeline.
    logs: Option<SdkLoggerProvider>,
    /// Held for its `Drop`, which flushes the metrics pipeline: the field is never read, and a
    /// guard that dropped it early would lose the buffered metrics it exists to keep.
    #[allow(dead_code)]
    metrics: MetricsGuard,
}

impl TelemetryGuard {
    /// Whether spans are being exported. A span exists either way; this says whether it also
    /// leaves the process.
    #[must_use]
    pub fn exporting(&self) -> bool {
        self.exporting
    }

    /// The tracer provider the request spans use, so a service's own spans (the model gateway's GenAI
    /// inference spans) are made on the same pipeline, with the same resource, and join a request's
    /// trace.
    #[must_use]
    pub fn tracer_provider(&self) -> &SdkTracerProvider {
        &self.provider
    }

    /// The logger provider the log bridge uses, when logs are exported. A service that emits its own
    /// OpenTelemetry log records (the model gateway's usage event) uses this one.
    #[must_use]
    pub fn logger_provider(&self) -> Option<&SdkLoggerProvider> {
        self.logs.as_ref()
    }
}

impl Drop for TelemetryGuard {
    fn drop(&mut self) {
        if let Err(error) = self.provider.shutdown()
            && self.exporting
        {
            tracing::warn!(%error, "flushing spans on shutdown failed");
        }
    }
}

/// Install the global subscriber with the default filter (a test harness that installed its own
/// subscriber is left alone).
pub fn init_with(
    service_name: &str,
    log_format: Option<&str>,
    otlp_endpoint: Option<&str>,
) -> TelemetryGuard {
    init_configured(service_name, log_format, None, otlp_endpoint)
}

/// Install the global subscriber from a service's `telemetry` settings (ADR-0053). Idempotent for
/// the subscriber (`try_init`); a failure to build the exporter is logged and tracing continues
/// without it, because losing traces must never stop the service from serving. The filter is
/// `RUST_LOG` when it is set and not blank, else `log_filter`, else the default ([`choose_filter`]); an invalid directive is
/// reported on stderr and the next source is used. [`redaction_filter`] holds whatever the filter says.
pub fn init_configured(
    service_name: &str,
    log_format: Option<&str>,
    log_filter: Option<&str>,
    otlp_endpoint: Option<&str>,
) -> TelemetryGuard {
    init_configured_with_headers(service_name, log_format, log_filter, otlp_endpoint, &[])
}

/// Where the log filter came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FilterSource {
    /// The `RUST_LOG` environment variable.
    Env,
    /// `telemetry.logFilter` of the configuration file.
    Config,
    /// [`DEFAULT_FILTER`].
    Default,
}

impl FilterSource {
    fn name(self) -> &'static str {
        match self {
            Self::Env => "RUST_LOG",
            Self::Config => "telemetry.logFilter",
            Self::Default => "the default filter",
        }
    }
}

/// The filter [`choose_filter`] picked.
#[derive(Debug)]
pub struct ChosenFilter {
    /// The filter to install.
    pub filter: EnvFilter,
    /// Where it came from.
    pub source: FilterSource,
    /// The sources that were set but not valid directives, in the order they were tried.
    pub invalid: Vec<FilterSource>,
}

/// Picks the log filter: `rust_log` (the value of `RUST_LOG`) when set and not blank, else `log_filter`
/// (`telemetry.logFilter`), else [`DEFAULT_FILTER`]. A value that is not a valid directive is skipped and named in
/// `invalid`, and the next source is tried. It reads no environment, so a test passes the value in.
///
/// Whatever it picks, [`redaction_filter`] still holds: another library's events stay at INFO and above, and its spans are
/// dropped, however verbose the directive.
#[must_use]
pub fn choose_filter(rust_log: Option<&str>, log_filter: Option<&str>) -> ChosenFilter {
    let mut invalid = Vec::new();
    let candidates = [
        (FilterSource::Env, rust_log.filter(|v| !v.trim().is_empty())),
        (FilterSource::Config, log_filter),
    ];
    for (source, directive) in candidates {
        let Some(directive) = directive else { continue };
        match EnvFilter::try_new(directive) {
            Ok(filter) => {
                return ChosenFilter {
                    filter,
                    source,
                    invalid,
                };
            }
            Err(_) => invalid.push(source),
        }
    }
    ChosenFilter {
        filter: EnvFilter::new(DEFAULT_FILTER),
        source: FilterSource::Default,
        invalid,
    }
}

/// Whether the stdout log is JSON lines: always, unless the format is `text` (owner, 2026-12-01: every
/// deployed application logs JSON). `None` is JSON, so a service without a `telemetry` section does too.
fn wants_json(log_format: Option<&str>) -> bool {
    !log_format.is_some_and(|value| value.trim().eq_ignore_ascii_case("text"))
}

/// [`init_configured`] with headers sent on every OTLP request of the three signals (spans, logs,
/// metrics). The model gateway needs this for a collector that asks for an `authorization`; the values
/// are the caller's to read from files, and are never logged.
pub fn init_configured_with_headers(
    service_name: &str,
    log_format: Option<&str>,
    log_filter: Option<&str>,
    otlp_endpoint: Option<&str>,
    headers: &[(String, String)],
) -> TelemetryGuard {
    let chosen = choose_filter(std::env::var("RUST_LOG").ok().as_deref(), log_filter);
    for source in &chosen.invalid {
        eprintln!(
            "telemetry: {} is not a valid log filter directive; ignored",
            source.name()
        );
    }
    let filter = chosen.filter;

    // A tracer provider exists whether or not anything exports from it. Without one the bridge
    // layer has no tracer, `Context::current()` carries no span context, and nothing is injected on
    // an outbound call — so a trace would stop at every service boundary even in a deployment that
    // does set an endpoint. The exporter is the only part the endpoint switches on.
    let (provider, exporting) = match otlp_endpoint.filter(|value| !value.trim().is_empty()) {
        None => (SdkTracerProvider::builder().build(), false),
        Some(endpoint) => match build_provider(service_name, endpoint, headers) {
            Ok(provider) => (provider, true),
            Err(error) => {
                eprintln!("telemetry: OTLP exporter not started: {error}");
                (SdkTracerProvider::builder().build(), false)
            }
        },
    };
    // Propagation is free and must not depend on an endpoint: it is what a caller's `traceparent`
    // is read with, and what [`TracedClient`] writes onto the next call.
    opentelemetry::global::set_text_map_propagator(TraceContextPropagator::new());
    let otel_layer =
        tracing_opentelemetry::layer().with_tracer(provider.tracer(service_name.to_owned()));

    // Logs go over OTLP too, on the same switch, and through the same filters: the redaction
    // filter and `RUST_LOG` wrap the OTLP layer as they wrap the stdout one, so whatever reaches
    // the stdout line reaches the collector and nothing else does. The field rule itself is not a
    // runtime filter: it is held by `tests/fields.rs` (every `tracing` macro in the workspace) and
    // by each service's redaction test, which is what ADR-0025 asks for.
    let (logs, log_layer) = match otlp_endpoint.filter(|value| !value.trim().is_empty()) {
        None => (None, None),
        Some(endpoint) => match build_logger(service_name, endpoint, headers) {
            Ok(provider) => {
                let layer = opentelemetry_appender_tracing::layer::OpenTelemetryTracingBridge::new(
                    &provider,
                );
                (Some(provider), Some(layer))
            }
            Err(error) => {
                eprintln!("telemetry: OTLP log exporter not started: {error}");
                (None, None)
            }
        },
    };

    let json = wants_json(log_format);
    let base = Registry::default()
        .with(redaction_filter())
        .with(filter)
        .with(otel_layer)
        .with(log_layer);
    let _ = if json {
        base.with(tracing_subscriber::fmt::layer().json().with_ansi(false))
            .try_init()
    } else {
        base.with(tracing_subscriber::fmt::layer().with_ansi(false))
            .try_init()
    };

    // The metrics pipeline takes the same endpoint (it applies its own empty check), so one
    // value switches both signals, and one guard flushes both. A failure there never reaches a
    // span: `metrics::init` logs and stays off.
    let metrics = metrics::init_with_headers(service_name, otlp_endpoint, headers);
    TelemetryGuard {
        provider,
        exporting,
        logs,
        metrics,
    }
}

/// A `reqwest::Client` whose every request carries the current trace's `traceparent`.
///
/// This is the outbound half of [`RequestSpan`]: that makes the request span a child of the
/// caller's `traceparent`, and this writes the span's own context onto the next call, so one trace
/// follows a call across a service boundary. It is a wrapper rather than a middleware because
/// `reqwest::Client` has none; a service hands its own client in and calls `get`/`post`/`request`
/// on this instead.
///
/// With no trace in flight (a background task, or a service that never installed telemetry) nothing
/// is written: the propagator's no-op context injects no header, and the call is unchanged.
#[derive(Clone, Debug)]
pub struct TracedClient {
    inner: reqwest::Client,
}

impl TracedClient {
    /// Wrap `inner`: every request it makes through this type carries the current trace's
    /// `traceparent`.
    #[must_use]
    pub fn new(inner: reqwest::Client) -> Self {
        Self { inner }
    }

    /// The client underneath, for the callers that need it directly (a raw `execute`, a stream).
    #[must_use]
    pub fn inner(&self) -> &reqwest::Client {
        &self.inner
    }

    pub fn get(&self, url: impl reqwest::IntoUrl) -> reqwest::RequestBuilder {
        traced(self.inner.get(url))
    }

    pub fn post(&self, url: impl reqwest::IntoUrl) -> reqwest::RequestBuilder {
        traced(self.inner.post(url))
    }

    pub fn put(&self, url: impl reqwest::IntoUrl) -> reqwest::RequestBuilder {
        traced(self.inner.put(url))
    }

    pub fn delete(&self, url: impl reqwest::IntoUrl) -> reqwest::RequestBuilder {
        traced(self.inner.delete(url))
    }

    pub fn request(
        &self,
        method: reqwest::Method,
        url: impl reqwest::IntoUrl,
    ) -> reqwest::RequestBuilder {
        traced(self.inner.request(method, url))
    }
}

/// The W3C trace headers the current span's context injects, for a caller that builds its own
/// request instead of a [`reqwest::RequestBuilder`]: a generated client's authorizer returns a
/// list of headers, and this is that list.
///
/// Empty outside a span, exactly like [`TracedClient`]: a background task, or a service that
/// never installed telemetry, injects nothing.
#[must_use]
pub fn trace_headers() -> Vec<(String, String)> {
    let mut headers: Vec<(String, String)> = Vec::new();
    opentelemetry::global::get_text_map_propagator(|propagator| {
        propagator.inject_context(
            &opentelemetry::Context::current(),
            &mut HeaderInjector(&mut headers),
        );
    });
    headers
}

/// `builder` with the current trace's `traceparent` on it, when there is one.
fn traced(builder: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
    trace_headers()
        .into_iter()
        .fold(builder, |builder, (name, value)| {
            builder.header(name, value)
        })
}

/// Collects the propagator's writes; a header name or value it cannot represent is dropped, never
/// panicked on (the propagator only ever writes ASCII header names and values).
struct HeaderInjector<'a>(&'a mut Vec<(String, String)>);

impl opentelemetry::propagation::Injector for HeaderInjector<'_> {
    fn set(&mut self, key: &str, value: String) {
        self.0.push((key.to_owned(), value));
    }
}

/// The URL of one OTLP/HTTP signal for `endpoint`: the base URL with `/{signal}` added, a path
/// already naming a signal kept or replaced — never followed (`…/v1/traces/v1/metrics` is a 404 at
/// every collector, and an operator pasting the span path is the likeliest way to make one).
/// `signal` is `v1/traces`, `v1/metrics` or `v1/logs`.
pub(crate) fn signal_endpoint(endpoint: &str, signal: &str) -> String {
    let base = endpoint.trim_end_matches('/');
    let base = base
        .strip_suffix("/v1/traces")
        .or_else(|| base.strip_suffix("/v1/metrics"))
        .or_else(|| base.strip_suffix("/v1/logs"))
        .unwrap_or(base);
    if base.ends_with(&format!("/{signal}")) {
        base.to_owned()
    } else {
        format!("{base}/{signal}")
    }
}

/// The OTLP/HTTP log pipeline: the same resource as the spans, so a log and a span of one service
/// are attributed alike.
fn build_logger(
    service_name: &str,
    endpoint: &str,
    headers: &[(String, String)],
) -> Result<SdkLoggerProvider, Box<dyn std::error::Error>> {
    let exporter = opentelemetry_otlp::LogExporter::builder()
        .with_http()
        .with_protocol(opentelemetry_otlp::Protocol::HttpBinary)
        .with_endpoint(signal_endpoint(endpoint, "v1/logs"))
        .with_headers(headers.iter().cloned().collect())
        .build()?;
    Ok(SdkLoggerProvider::builder()
        .with_batch_exporter(exporter)
        .with_resource(
            Resource::builder()
                .with_service_name(service_name.to_owned())
                .with_attribute(KeyValue::new("service.version", env!("CARGO_PKG_VERSION")))
                .build(),
        )
        .build())
}

fn build_provider(
    service_name: &str,
    endpoint: &str,
    headers: &[(String, String)],
) -> Result<SdkTracerProvider, Box<dyn std::error::Error>> {
    // OTLP/HTTP wants the signal path; a bare base URL is the common way to configure it.
    let endpoint = signal_endpoint(endpoint, "v1/traces");
    let exporter = opentelemetry_otlp::SpanExporter::builder()
        .with_http()
        .with_endpoint(endpoint)
        .with_headers(headers.iter().cloned().collect())
        .build()?;
    Ok(SdkTracerProvider::builder()
        .with_batch_exporter(exporter)
        .with_resource(
            Resource::builder()
                .with_service_name(service_name.to_owned())
                .with_attribute(KeyValue::new("service.version", env!("CARGO_PKG_VERSION")))
                .build(),
        )
        .build())
}

struct HeaderExtractor<'a>(&'a axum::http::HeaderMap);

impl Extractor for HeaderExtractor<'_> {
    fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key).and_then(|value| value.to_str().ok())
    }

    fn keys(&self) -> Vec<&str> {
        self.0.keys().map(axum::http::HeaderName::as_str).collect()
    }
}

/// Middleware: close the request's metrics once the response is known.
///
/// The caller's `traceparent` used to be applied here, with `set_parent` on the current span. That
/// could not work: this middleware runs *inside* the trace layer's span, so the OpenTelemetry span
/// already had its trace id. The parent is applied in [`RequestSpan::make_span`] now, where the
/// span is built.
///
/// The metrics are why this middleware and not the tower-http trace layer's callbacks
/// ([`RequestSpan`] / [`RequestDone`]): the route template exists only at `make_span` (the
/// request's extensions) and the status and latency only at `on_response` (the response), and
/// the trace layer hands nothing from one to the other (`make_span` sees the request by shared
/// reference, so it cannot even stash the template). Here the router has already matched, so
/// the template is [`MatchedPath`] — or `unmatched` for the fallback, never the URI — and the
/// RPC operation passes [`rpc_method`]'s gate. Probes (`/healthz*`) are skipped, like their
/// spans. Metrics being off ([`metrics::init`] without an endpoint) makes every record a no-op.
pub async fn record_http_metrics(request: Request, next: Next) -> Response {
    // The route template and the URI are **cloned**, not owned: `next.run` consumes the request,
    // and both types are refcounted (`MatchedPath` wraps an `Arc<str>`, `Uri` holds `Bytes`), so
    // this keeps the labels alive across the await without allocating a `String` per request
    // What is recorded below is only ever what the router matched and the gate let
    // through — a request's URI, query, headers and body have no way into a label.
    let matched = request.extensions().get::<MatchedPath>().cloned();
    let uri = request.uri().clone();
    let started = Instant::now();
    let response = next.run(request).await;
    let status = response.status().as_u16();
    let (route, operation) = metric_labels(matched.as_ref().map(MatchedPath::as_str), uri.path());
    if !route.starts_with("/healthz") {
        metrics::record_http_request(route, status, started.elapsed().as_secs_f64());
        if let Some(operation) = operation {
            metrics::record_rpc_request(operation, status);
        }
    }
    response
}

/// The metric labels a request earns: the router's **template** (`/api/orders/{id}`, or
/// `unmatched` when it matched nothing) and, on the RPC route only, the operation [`rpc_method`]
/// lets through. Pure, so the rule that matters is testable without a collector: a URI, a query, a
/// header and a body have no way into either label — the only inputs are the template the router
/// matched and the path `rpc_method` already gates.
fn metric_labels<'a>(route: Option<&'a str>, path: &'a str) -> (&'a str, Option<&'a str>) {
    let route = route.unwrap_or("unmatched");
    (route, rpc_method(route, path))
}

#[cfg(test)]
mod metric_labels_tests {
    use super::metric_labels;

    /// What a request carries, none of which may reach a label.
    const QUERY_SECRET: &str = "qry-7a1f0c3e5b9d2f4a";
    const CONCRETE_ID: &str = "ord_1";
    const PHONE: &str = "237699001122";

    #[test]
    fn a_matched_route_is_its_template_never_the_uri() {
        let path = format!("/api/orders/{CONCRETE_ID}");
        let (route, operation) = metric_labels(Some("/api/orders/{id}"), &path);
        assert_eq!(route, "/api/orders/{id}");
        assert_eq!(operation, None, "not an RPC route");
    }

    #[test]
    fn a_query_string_never_reaches_a_label() {
        let path = format!("/api/orders/{CONCRETE_ID}?state=st-1&token={QUERY_SECRET}");
        let (route, _) = metric_labels(Some("/api/orders/{id}"), &path);
        assert!(!route.contains(QUERY_SECRET));
        assert!(!route.contains("st-1"));
        assert!(
            !route.contains(CONCRETE_ID),
            "the template, not the path: {route}"
        );
    }

    #[test]
    fn an_unmatched_request_is_labelled_unmatched_never_its_path() {
        let path = format!("/{QUERY_SECRET}/whatever");
        let (route, operation) = metric_labels(None, &path);
        assert_eq!(route, "unmatched");
        assert_eq!(operation, None);
    }

    #[test]
    fn an_rpc_request_carries_its_operation() {
        // The middleware passes `uri().path()`, which never holds a query: a `?msisdn=…` a caller
        // sent is not part of this string at all, and `rpc_method` would refuse one that were.
        let (route, operation) = metric_labels(Some("/rpc/{op_id}"), "/rpc/procedure.createOrder");
        assert_eq!(route, "/rpc/{op_id}");
        assert_eq!(operation, Some("procedure.createOrder"));
        assert!(
            !operation.unwrap_or_default().contains(PHONE),
            "{operation:?}"
        );
    }

    #[test]
    fn a_path_that_carries_a_query_gets_no_operation() {
        // What the middleware never passes, but the gate must refuse it anyway.
        let (_, operation) = metric_labels(
            Some("/rpc/{op_id}"),
            "/rpc/procedure.createOrder?msisdn=237699001122",
        );
        assert_eq!(operation, None);
    }

    #[test]
    fn an_rpc_path_that_is_not_a_schema_operation_carries_no_operation() {
        let (_, operation) = metric_labels(Some("/rpc/{op_id}"), "/rpc/../../etc/passwd");
        assert_eq!(operation, None, "rpc_method refuses what is not an op");
    }
}

#[cfg(test)]
mod signal_endpoint_tests {
    use super::signal_endpoint;

    #[test]
    fn a_bare_base_url_gets_each_signal_path() {
        for signal in ["v1/traces", "v1/metrics", "v1/logs"] {
            assert_eq!(
                signal_endpoint("http://alloy:4318", signal),
                format!("http://alloy:4318/{signal}")
            );
        }
    }

    #[test]
    fn a_path_naming_a_signal_is_replaced_never_followed() {
        // An operator is likeliest to paste the span path; every signal must still land on its own
        // path rather than after it.
        for signal in ["v1/traces", "v1/metrics", "v1/logs"] {
            for pasted in ["v1/traces", "v1/metrics", "v1/logs"] {
                assert_eq!(
                    signal_endpoint(&format!("http://alloy:4318/{pasted}"), signal),
                    format!("http://alloy:4318/{signal}"),
                    "pasted {pasted}, wanted {signal}"
                );
            }
        }
    }
}

#[cfg(test)]
mod starts_like_tests {
    use super::starts_like;

    /// The filter runs on **every** event and span, so `starts_like` compares without allocating
    /// These cases pin the answers the allocating version gave, so the rewrite cannot
    /// change what is recorded: a crate matches its prefix exactly, or its prefix followed by
    /// `_` — `authkestra_op` is `authkestra`'s, `authkestraa` is not.
    #[test]
    fn a_crate_matches_its_prefix_or_its_prefix_and_an_underscore() {
        assert!(starts_like("another_bff", &["another_bff"]));
        assert!(starts_like("another_bff::handlers", &["another_bff"]));
        assert!(starts_like("authkestra_op::token", &["authkestra"]));
        assert!(starts_like(
            "another_idp::x",
            &["another_bff", "another_idp"]
        ));
        assert!(!starts_like("authkestraa::x", &["authkestra"]));
        assert!(!starts_like("hyper::proto", &["authkestra"]));
        assert!(!starts_like("", &["authkestra"]));
        assert!(!starts_like("anything", &[]));
    }
}

#[cfg(test)]
mod metric_labels_template_tests {
    use super::metric_labels;

    /// The labels a request earns are the router's **template** and, on the RPC route only, the
    /// operation the gate lets through. Pinned here because `record_http_metrics` now carries them
    /// across the await by cloning the `MatchedPath` and the `Uri` rather than owning their
    /// strings: the values must be exactly what the owning version produced.
    #[test]
    fn the_labels_are_the_template_and_a_gated_operation() {
        // A matched route with a concrete path: the template, never the URI.
        assert_eq!(
            metric_labels(Some("/login/email/link"), "/login/email/link"),
            ("/login/email/link", None)
        );
        // The RPC route keeps only a schema-shaped operation.
        assert_eq!(
            metric_labels(Some("/rpc/{op_id}"), "/rpc/procedure.createOrder"),
            ("/rpc/{op_id}", Some("procedure.createOrder"))
        );
        // Anything that is not that shape records no operation, though the route still matches.
        assert_eq!(
            metric_labels(Some("/rpc/{op_id}"), "/rpc/not%20an%20op"),
            ("/rpc/{op_id}", None)
        );
        // Nothing matched: the fallback label, and no operation even if the path looks like one.
        assert_eq!(
            metric_labels(None, "/rpc/procedure.createOrder"),
            ("unmatched", None)
        );
    }
}

#[cfg(test)]
mod log_format_tests {
    use super::{DEFAULT_FILTER, EnvFilter, FilterSource, choose_filter, wants_json};

    #[test]
    fn json_is_the_default_and_only_text_turns_it_off() {
        assert!(wants_json(None), "no format: JSON");
        assert!(wants_json(Some("json")));
        assert!(wants_json(Some("JSON")));
        assert!(
            wants_json(Some("")),
            "an empty word is not a request for text"
        );
        assert!(!wants_json(Some("text")));
        assert!(!wants_json(Some(" Text ")));
    }

    #[test]
    fn the_filter_comes_from_rust_log_then_the_file_then_the_default() {
        let pick = |env, file| {
            let chosen = choose_filter(env, file);
            (chosen.source, chosen.filter.to_string(), chosen.invalid)
        };
        let (source, text, invalid) = pick(Some("debug"), Some("warn"));
        assert_eq!(
            (source, text.as_str(), invalid.len()),
            (FilterSource::Env, "debug", 0)
        );
        let (source, text, _) = pick(None, Some("warn"));
        assert_eq!((source, text.as_str()), (FilterSource::Config, "warn"));
        // A blank RUST_LOG is not set.
        let (source, _, invalid) = pick(Some("  "), Some("warn"));
        assert_eq!((source, invalid.len()), (FilterSource::Config, 0));
        let (source, text, _) = pick(None, None);
        assert_eq!(
            (source, text.as_str()),
            (
                FilterSource::Default,
                EnvFilter::new(DEFAULT_FILTER).to_string().as_str()
            )
        );
    }

    #[test]
    fn an_invalid_directive_falls_back_to_the_next_source() {
        let chosen = choose_filter(Some("info,[bad"), Some("warn"));
        assert_eq!(chosen.source, FilterSource::Config);
        assert_eq!(chosen.invalid, vec![FilterSource::Env]);
        let chosen = choose_filter(Some("info,[bad"), Some("also[bad"));
        assert_eq!(chosen.source, FilterSource::Default);
        assert_eq!(
            chosen.invalid,
            vec![FilterSource::Env, FilterSource::Config]
        );
    }
}
