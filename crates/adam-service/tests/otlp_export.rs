//! The real OTLP/HTTP export path: a collector in this process receives what the production
//! exporter sends, decodes the protobuf, and the spans it holds carry the route and no secret.
//!
//! `redaction.rs` proves the *span's content* through the in-memory exporter; this proves the same
//! invariant **after** the exporter serialised it, which is the half a collector can actually see
//! (ANR-1446). It is also the only test that exercises `telemetry::init_with`'s OTLP/HTTP protobuf
//! exporter at all — the other telemetry tests run with no endpoint, by design.

use std::sync::Arc;

use std::time::Duration;

use adam_service::serve::serve_listener;
use adam_service::telemetry;
use axum::{
    Router,
    body::Bytes,
    extract::State,
    http::StatusCode,
    routing::{get, post},
};
use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
use opentelemetry_proto::tonic::trace::v1::Span;
use prost::Message as _;
use tokio::sync::Mutex;

const LINK_TOKEN: &str = "lnk-3f9a1c0e7b2d4a6f";
const BEARER: &str = "bearer-sentinel-4a7c9e1f";
const COOKIE: &str = "sess-7d1e5c2a9b";
const PHONE: &str = "+237699001122";

/// The OTLP/HTTP collector this process runs: every `POST /v1/traces` body, decoded.
#[derive(Clone, Default)]
struct Collector(Arc<Mutex<Vec<ExportTraceServiceRequest>>>);

impl Collector {
    /// `POST /v1/traces`: decode the export or refuse it. A body that does not decode is a 400
    /// and is **not** kept, so a malformed export can never be counted as evidence.
    async fn traces(State(collector): State<Self>, body: Bytes) -> StatusCode {
        match ExportTraceServiceRequest::decode(body.as_ref()) {
            Ok(request) => {
                collector.0.lock().await.push(request);
                StatusCode::OK
            }
            Err(_) => StatusCode::BAD_REQUEST,
        }
    }

    /// Every span received so far, flattened out of its resource and scope.
    async fn spans(&self) -> Vec<Span> {
        let requests = self.0.lock().await;
        requests
            .iter()
            .flat_map(|request| request.resource_spans.iter())
            .flat_map(|resource| resource.scope_spans.iter())
            .flat_map(|scope| scope.spans.iter().cloned())
            .collect()
    }

    /// How many export requests arrived: a test that received none checked nothing.
    async fn requests(&self) -> usize {
        self.0.lock().await.len()
    }
}

/// Serve the collector on a loopback port. Deliberately **not** `serve_listener`: that installs
/// `request_tracing`, so the collector would export spans about receiving spans, into itself.
async fn serve_collector(collector: Collector) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("a loopback port");
    let base = format!(
        "http://{}",
        listener.local_addr().expect("the bound address")
    );
    let router = Router::new()
        .route("/v1/traces", post(Collector::traces))
        // One endpoint switches every signal on, so the exporter also posts these two; a 200 keeps
        // its warnings out of the test's own log.
        .route("/v1/metrics", post(|| async { StatusCode::OK }))
        .route("/v1/logs", post(|| async { StatusCode::OK }))
        .with_state(collector);
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    base
}

/// Serve `router` the way every service does, with the request-tracing layer.
async fn serve(router: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("a loopback port");
    let base = format!(
        "http://{}",
        listener.local_addr().expect("the bound address")
    );
    tokio::spawn(serve_listener(router, listener, std::future::pending()));
    base
}

/// The value of one attribute of a span, as text.
fn attribute<'a>(span: &'a Span, key: &str) -> Option<&'a str> {
    span.attributes
        .iter()
        .find(|attribute| attribute.key == key)
        .and_then(|attribute| attribute.value.as_ref())
        .and_then(|value| value.value.as_ref())
        .map(|value| match value {
            opentelemetry_proto::tonic::common::v1::any_value::Value::StringValue(text) => {
                text.as_str()
            }
            _ => "",
        })
}

/// Wait until the collector holds a `request` span, then answer with everything it has. Bounded,
/// and it fails loudly rather than returning an empty list: "nothing arrived" must never pass.
async fn wait_for_request_span(collector: &Collector) -> Vec<Span> {
    for _ in 0..200 {
        let spans = collector.spans().await;
        if spans.iter().any(|span| span.name == "request") {
            return spans;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!(
        "no `request` span reached the collector within ten seconds ({} export request(s) arrived)",
        collector.requests().await
    );
}

#[tokio::test]
async fn the_exporter_sends_the_request_span_over_otlp_and_no_secret_rides_along() {
    let collector = Collector::default();
    let endpoint = serve_collector(collector.clone()).await;

    // The production pipeline, pointed at this process's collector: the same exporter a deployment
    // uses, over the same OTLP/HTTP protobuf wire.
    let guard = telemetry::init_with("adam-service-otlp", None, Some(endpoint.as_str()));
    assert!(guard.exporting(), "an endpoint means the exporter is on");

    let base = serve(Router::new().route(
        "/login/email/link",
        get(|| async {
            tracing::info!(order_id = "ord_1", "handled");
            "ok"
        }),
    ))
    .await;
    let response = reqwest::Client::new()
        .get(format!(
            "{base}/login/email/link?state=st-1&token={LINK_TOKEN}&phone={PHONE}"
        ))
        .header("authorization", format!("Bearer {BEARER}"))
        .header("cookie", format!("session={COOKIE}"))
        .send()
        .await
        .expect("the service answers");
    assert_eq!(response.status(), 200);

    // A service flushes on shutdown by dropping its guard; the test does the same, then reads what
    // the collector actually received.
    drop(guard);
    let spans = wait_for_request_span(&collector).await;

    let request = spans
        .iter()
        .find(|span| span.name == "request")
        .expect("the request span");
    assert_eq!(
        attribute(request, "http.route"),
        Some("/login/email/link"),
        "the span names the route template, not the URI"
    );
    assert_eq!(
        attribute(request, "http.request.method"),
        Some("GET"),
        "and the method"
    );
    assert_eq!(
        request.trace_id.len(),
        16,
        "a W3C trace id, on the wire as 16 bytes"
    );
    assert!(
        request.trace_id.iter().any(|byte| *byte != 0),
        "a real trace id, not the invalid all-zero one"
    );
    assert_eq!(request.span_id.len(), 8, "and an 8-byte span id");

    // Nothing the request carried rides along — not in an attribute, an event, or a link.
    let everything = format!("{spans:?}");
    for secret in [LINK_TOKEN, BEARER, COOKIE, PHONE] {
        assert!(
            !everything.contains(secret),
            "an exported span carries {secret:?}: {everything}"
        );
    }
    // The URL's own fields are not exported either, which is what keeps the query out.
    for key in ["http.uri", "http.target", "url.query", "url.full"] {
        assert!(
            attribute(request, key).is_none(),
            "the request span must not carry {key}"
        );
    }
}
