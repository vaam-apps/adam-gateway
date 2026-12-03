//! The request span every service serves behind records the route, never what the request carried.
//!
//! A request with a token in its query string, a bearer token, a cookie and a phone number in its
//! body goes through `serve_listener` (the layer stack every service runs) while everything is
//! captured at TRACE: none of those values may reach a log line or an exported span.

use adam_service::{serve::serve_listener, testing::capture_telemetry};
use axum::{
    Router,
    routing::{get, post},
};

const LINK_TOKEN: &str = "lnk-3f9a1c0e7b2d4a6f";
const BEARER: &str = "eyJhbGciOiJFZERTQSJ9.sentinel-bearer.c2lnbmF0dXJl";
const COOKIE: &str = "sess-7d1e5c2a9b";
const PHONE: &str = "+237699001122";
const LIBRARY_SECRET: &str = "hdr-5b0c9e2f41";
const OPAQUE: &str = "opq.9f2c7a1d3e";

async fn serve(router: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(serve_listener(router, listener, std::future::pending()));
    base
}

#[tokio::test]
async fn a_request_span_keeps_the_route_and_drops_the_query_headers_and_body() {
    let telemetry = capture_telemetry().await;
    let base = serve(
        Router::new()
            .route(
                "/login/email/link",
                get(|| async {
                    tracing::info!(order_id = "ord_1", "handled inside the request span");
                    "ok"
                }),
            )
            .route(
                "/rpc/{op_id}",
                post(|body: String| async move { body.len().to_string() }),
            )
            .route(
                "/library",
                get(|| async {
                    // What hyper, h2 or reqwest say at DEBUG: whatever they are handling.
                    tracing::debug!(target: "hyper::proto::h1", "parsed header {LIBRARY_SECRET}");
                    tracing::info!(target: "hyper::server", "a library's INFO line is kept");
                    "ok"
                }),
            )
            .route("/healthz", get(|| async { "ok" })),
    )
    .await;
    let http = reqwest::Client::new();

    let link = http
        .get(format!(
            "{base}/login/email/link?state=st-1&token={LINK_TOKEN}"
        ))
        .bearer_auth(BEARER)
        .header("cookie", format!("session={COOKIE}"))
        .send()
        .await
        .unwrap();
    assert_eq!(link.status(), 200);
    let rpc = http
        .post(format!("{base}/rpc/procedure.createOrder?msisdn={PHONE}"))
        .bearer_auth(BEARER)
        .body(format!(r#"{{"args":{{"msisdn":"{PHONE}"}}}}"#))
        .send()
        .await
        .unwrap();
    assert_eq!(rpc.status(), 200);
    let unmatched = http
        .get(format!("{base}/{LINK_TOKEN}/whatever"))
        .send()
        .await
        .unwrap();
    assert_eq!(unmatched.status(), 404);
    // An unmatched path shaped like an RPC call: its "operation" is not recorded.
    let lookalike = http
        .post(format!("{base}/x/rpc/{OPAQUE}"))
        .send()
        .await
        .unwrap();
    assert_eq!(lookalike.status(), 404);
    http.get(format!("{base}/library")).send().await.unwrap();
    http.get(format!("{base}/healthz")).send().await.unwrap();

    telemetry
        .assert_never_recorded(&[LINK_TOKEN, BEARER, COOKIE, PHONE, LIBRARY_SECRET, OPAQUE])
        .await;
    telemetry.assert_fields_allowed().await;

    // It checked something: the spans are there, with what they may carry.
    let spans = telemetry.spans();
    assert!(telemetry.span_count() >= 3, "{spans}");
    assert!(spans.contains("/login/email/link"), "{spans}");
    assert!(spans.contains("procedure.createOrder"), "{spans}");
    assert!(spans.contains("unmatched"), "{spans}");
    assert!(
        !spans.contains("/healthz"),
        "probes are not traced: {spans}"
    );
    let logs = telemetry.logs().await;
    assert!(
        logs.contains("a library's INFO line is kept"),
        "a library's INFO events are kept: {logs}"
    );
    assert!(
        logs.contains("handled inside the request span") && logs.contains("http.route"),
        "the handler's line carries the request span: {logs}"
    );
}
