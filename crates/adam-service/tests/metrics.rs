//! Metrics stay off without an endpoint, and recording is a no-op that never panics — the same
//! switch the spans have.
//!
//! The label rule that matters (a route *template*, never a URI, a query, a header or a body) is
//! unit-tested beside the middleware that applies it (`telemetry::metric_labels_tests`). A real
//! OTLP export cannot be driven from an integration test here: the SDK's periodic reader exports
//! from a thread of its own, and the HTTP client it uses needs a Tokio reactor on that thread, so
//! the pipeline is proven by construction and by the label rule, not by a collector.

use adam_service::metrics;

#[test]
fn without_an_endpoint_nothing_is_installed_and_recording_never_panics() {
    for endpoint in [None, Some(""), Some("   ")] {
        let guard = metrics::init("another-metrics-test", endpoint);
        assert!(!guard.exporting(), "no endpoint, no export: {endpoint:?}");
        // The label set is a template and fixed words; with nothing installed this must be a
        // no-op, and it must never panic whichever of these tests ran first.
        metrics::record_http_request("/probe/only", 200, 0.01);
        metrics::record_rpc_request("probe.op", 200);
        metrics::record_dependency_failure("probe-dep");
        drop(guard);
    }
}
