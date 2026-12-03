//! Metrics, off unless the endpoint is set — the same switch as the spans ([`crate::telemetry`]):
//! when `OTEL_EXPORTER_OTLP_ENDPOINT` is set both signals go over OTLP/HTTP (metrics to its
//! `/v1/metrics`, the sibling of the spans' `/v1/traces`); when it is not, a developer's `cargo
//! run` and every test export nothing, and a deployment turns both on with one value.
//!
//! Naming follows the Prometheus convention — `_total` for a counter, `_seconds` for the latency
//! histogram — carried by OTLP like the spans, so the names a dashboard queries are the ones
//! below: `http_requests_total` and `http_request_duration_seconds` (count and latency per
//! request: the golden signals), `rpc_requests_total` (one RPC call, by its operation),
//! `dependency_failures_total` (a dependency did not answer).
//!
//! # What may be recorded
//!
//! The same line as the telemetry module holds (architecture section 8.3, ADR-0025): no metric
//! carries a person's data. The label set is closed — `service`; `route`, the route *template*
//! the router matched (`/login/email/link`, and `unmatched` when it matched nothing; never a
//! URI, so never a query string, a token or an id a concrete path would carry); `status`, the
//! class `2xx` / `4xx` / `5xx`; `operation`, an RPC operation out of a schema; `dependency`, a
//! fixed word from the caller's own code. The signatures enforce it: [`record_http_request`]
//! takes the route as a plain `&str`, so a caller has no way to pass a header, a query or a
//! body, and the middleware ([`crate::telemetry`]) is the one caller that matters, reading the
//! router's template.

use opentelemetry::{
    KeyValue,
    metrics::{Counter, Histogram},
};
use opentelemetry_otlp::{WithExportConfig as _, WithHttpConfig as _};
use opentelemetry_sdk::{Resource, metrics::SdkMeterProvider};
use tokio::sync::OnceCell;

/// The instruments a service records, created once by [`init`].
struct Instruments {
    /// The `service` label, held as `Arc<str>`: `Value` stores a string as `OtelString`, whose
    /// ref-counted variant makes a clone a refcount bump rather than an allocation — and this one
    /// is cloned on every request, RPC call and dependency failure (ANR-1675).
    service: std::sync::Arc<str>,
    http_requests: Counter<u64>,
    http_duration: Histogram<f64>,
    rpc_requests: Counter<u64>,
    dependency_failures: Counter<u64>,
}

// tokio's cell: `get` and `set` are synchronous and take no runtime, and a process-wide instrument set needs no
// other primitive (ADR-0056).
static INSTRUMENTS: OnceCell<Instruments> = OnceCell::const_new();

/// Holds the OTLP metrics pipeline open; dropping it flushes buffered metrics.
/// [`crate::telemetry::TelemetryGuard`] keeps it beside the span provider, so the one guard a
/// service's `main` holds flushes both.
#[must_use = "dropping the guard immediately flushes and stops metric export"]
pub struct MetricsGuard {
    provider: Option<SdkMeterProvider>,
}

impl MetricsGuard {
    /// Whether metrics are being exported.
    #[must_use]
    pub fn exporting(&self) -> bool {
        self.provider.is_some()
    }
}

impl Drop for MetricsGuard {
    fn drop(&mut self) {
        if let Some(provider) = self.provider.take()
            && let Err(error) = provider.shutdown()
        {
            tracing::warn!(%error, "flushing metrics on shutdown failed");
        }
    }
}

/// Build the OTLP metrics pipeline from `endpoint` and install it as the global meter provider;
/// without an endpoint this returns a guard that exports nothing and every `record_*` below
/// stays a no-op. A failure to build is logged and metrics stay off, because losing metrics must
/// never stop the service from serving. Instruments are created once for the process: a caller
/// that inits twice (a test) keeps the first call's meter.
pub fn init(service_name: &str, endpoint: Option<&str>) -> MetricsGuard {
    init_with_headers(service_name, endpoint, &[])
}

/// [`init`] with headers sent on every OTLP request.
pub fn init_with_headers(
    service_name: &str,
    endpoint: Option<&str>,
    headers: &[(String, String)],
) -> MetricsGuard {
    let Some(endpoint) = endpoint.filter(|value| !value.trim().is_empty()) else {
        return MetricsGuard { provider: None };
    };
    match build_provider(service_name, endpoint, headers) {
        Ok(provider) => {
            opentelemetry::global::set_meter_provider(provider.clone());
            let meter = opentelemetry::global::meter("another-service");
            let _ = INSTRUMENTS.set(Instruments {
                service: std::sync::Arc::from(service_name),
                http_requests: meter.u64_counter("http_requests_total").build(),
                http_duration: meter
                    .f64_histogram("http_request_duration_seconds")
                    .with_unit("s")
                    .build(),
                rpc_requests: meter.u64_counter("rpc_requests_total").build(),
                dependency_failures: meter.u64_counter("dependency_failures_total").build(),
            });
            MetricsGuard {
                provider: Some(provider),
            }
        }
        Err(_error) => {
            // The build error's text embeds the endpoint; this line stays fixed so the value
            // never reaches a log.
            eprintln!("metrics: OTLP exporter not started");
            MetricsGuard { provider: None }
        }
    }
}

fn build_provider(
    service_name: &str,
    endpoint: &str,
    headers: &[(String, String)],
) -> Result<SdkMeterProvider, Box<dyn std::error::Error>> {
    // A programmatic endpoint is used as-is (only an env var gets the signal path appended), so the
    // signal path is added here, as `telemetry` does with `/v1/traces`. An operator who set the
    // endpoint to the span path (`…/v1/traces`, which the span pipeline accepts) gets that suffix
    // replaced rather than followed: `…/v1/traces/v1/metrics` is a 404 at every collector.
    let endpoint = crate::telemetry::signal_endpoint(endpoint, "v1/metrics");
    let exporter = opentelemetry_otlp::MetricExporter::builder()
        .with_http()
        .with_protocol(opentelemetry_otlp::Protocol::HttpBinary)
        .with_endpoint(endpoint)
        .with_headers(headers.iter().cloned().collect())
        .build()?;
    Ok(SdkMeterProvider::builder()
        .with_periodic_exporter(exporter)
        .with_resource(
            Resource::builder()
                .with_service_name(service_name.to_owned())
                .with_attribute(KeyValue::new("service.version", env!("CARGO_PKG_VERSION")))
                .build(),
        )
        .build())
}

/// One more request: counted and timed, under its route template.
///
/// `route` must be the router's template (`/login/email/link`) or `unmatched` for a request the
/// router sent to the fallback — the `&str` is all a caller gets, so a request's URI, query or
/// headers have no way in and a label can never carry a token or an id from a concrete path.
/// A no-op when [`init`] installed nothing (no endpoint).
pub fn record_http_request(route: &str, status: u16, seconds: f64) {
    let Some(instruments) = INSTRUMENTS.get() else {
        return;
    };
    let attributes = [
        KeyValue::new("service", instruments.service.clone()),
        KeyValue::new("route", route.to_owned()),
        KeyValue::new("status", status_class(status)),
    ];
    instruments.http_requests.add(1, &attributes);
    instruments.http_duration.record(seconds, &attributes);
}

/// One more RPC call, under its operation out of a schema (`procedure.createOrder`) — the name
/// the caller's own code or the schema wrote, never the path around it (the middleware passes
/// `rpc_method`'s output, which keeps only a schema-shaped name).
pub fn record_rpc_request(operation: &str, status: u16) {
    let Some(instruments) = INSTRUMENTS.get() else {
        return;
    };
    instruments.rpc_requests.add(
        1,
        &[
            KeyValue::new("service", instruments.service.clone()),
            KeyValue::new("operation", operation.to_owned()),
            KeyValue::new("status", status_class(status)),
        ],
    );
}

/// A dependency did not answer (PostgreSQL, another-idp, OpenObserve, vpay), by the name the
/// caller knows it under — a fixed word from its own code, never an error's text.
pub fn record_dependency_failure(dependency: &str) {
    let Some(instruments) = INSTRUMENTS.get() else {
        return;
    };
    instruments.dependency_failures.add(
        1,
        &[
            KeyValue::new("service", instruments.service.clone()),
            KeyValue::new("dependency", dependency.to_owned()),
        ],
    );
}

/// The status code's class. The label must stay a closed set even when a service answers
/// something outside 2xx/4xx/5xx, so anything else lands in `other`.
fn status_class(status: u16) -> &'static str {
    match status {
        200..=299 => "2xx",
        400..=499 => "4xx",
        500..=599 => "5xx",
        _ => "other",
    }
}

#[cfg(test)]
mod endpoint_tests {
    use crate::telemetry::signal_endpoint;

    fn metrics(endpoint: &str) -> String {
        signal_endpoint(endpoint, "v1/metrics")
    }

    #[test]
    fn a_bare_base_url_gets_the_metrics_path() {
        assert_eq!(metrics("http://alloy:4318"), "http://alloy:4318/v1/metrics");
        assert_eq!(
            metrics("http://alloy:4318/"),
            "http://alloy:4318/v1/metrics"
        );
    }

    #[test]
    fn a_signal_path_is_kept_or_replaced_never_followed() {
        assert_eq!(
            metrics("http://alloy:4318/v1/metrics"),
            "http://alloy:4318/v1/metrics"
        );
        // The span path is what an operator is likeliest to paste; it must not become
        // `…/v1/traces/v1/metrics`, which every collector answers with a 404.
        assert_eq!(
            metrics("http://alloy:4318/v1/traces"),
            "http://alloy:4318/v1/metrics"
        );
    }
}
