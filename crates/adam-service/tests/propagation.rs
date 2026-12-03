//! A call made through [`TracedClient`] carries the caller's own trace id, so a collector can join
//! the two services' spans.
//!
//! It also proves the inbound half (ANR-1497): a request that enters with a `traceparent` runs in
//! **that** trace, so a call arriving at the first service continues the caller's trace instead of
//! starting a new one. Before the fix the request span was built before the header was read, and a
//! request that entered with `4bf92f35…` produced an outbound `bd6a11ae…` — measured here, which is
//! how the bug was found.
//!
//! And the third seam (ANR-1585): [`trace_headers`], the header list a generated client's
//! authorizer returns, carries the same trace id — that is how the BFF's clients join a
//! trace they build themselves.
//!
//! Two real services over `serve_listener` (the layer stack every service runs), no collector and no
//! endpoint: propagation must work with neither, because a service that exports nothing still
//! belongs to the trace of the request it serves.
//!
//! **One test, one guard.** The subscriber is global and its provider is shut down when the guard
//! drops, so two tests in this binary would race: whichever installed first could finish and drop
//! its provider while the other was still making requests, and the second would see no trace at all
//! (measured — that is why this is one test).

use std::future::pending;

use adam_service::serve::serve_listener;
use adam_service::telemetry::{self, TelemetryGuard, TracedClient, trace_headers};
use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use opentelemetry::trace::TraceContextExt as _;
use tokio::sync::OnceCell;

/// The process-wide telemetry, installed once and kept for the whole test binary: dropping the
/// guard shuts the provider down, so it must outlive every request.
async fn telemetry_once() -> &'static TelemetryGuard {
    static GUARD: OnceCell<TelemetryGuard> = OnceCell::const_new();
    GUARD
        .get_or_init(|| async {
            let guard = telemetry::init_with("adam-service-propagation", None, None);
            assert!(!guard.exporting(), "no endpoint, no export");
            guard
        })
        .await
}

/// The trace id in a `traceparent` header (`00-<trace>-<span>-<flags>`), if there is one.
fn trace_id(headers: &HeaderMap) -> Option<String> {
    let value = headers.get("traceparent")?.to_str().ok()?;
    let mut parts = value.split('-');
    let version = parts.next()?;
    let trace = parts.next()?;
    (version == "00" && trace.len() == 32).then(|| trace.to_owned())
}

/// The service that is called: it answers with the trace id it was handed, or `none`.
async fn callee(headers: HeaderMap) -> String {
    trace_id(&headers).unwrap_or_else(|| "none".to_owned())
}

/// The trace id of the span this handler is running in, as `traceparent` spells it.
fn current_trace_id() -> String {
    let context = opentelemetry::Context::current();
    let span = context.span();
    let span_context = span.span_context();
    if span_context.is_valid() {
        format!(
            "{:032x}",
            u128::from_be_bytes(span_context.trace_id().to_bytes())
        )
    } else {
        "none".to_owned()
    }
}

/// The trace id a list of headers names, as `traceparent` spells it (`none` when absent).
fn trace_id_in(headers: &[(String, String)]) -> String {
    headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("traceparent"))
        .and_then(|(_, value)| value.split('-').nth(1))
        .filter(|trace| trace.len() == 32)
        .map_or_else(|| "none".to_owned(), str::to_owned)
}

/// The service that calls: it forwards through [`TracedClient`] and answers with its own trace id,
/// the trace id a generated client's authorizer would hand over ([`trace_headers`], ANR-1585) and
/// what the callee reported, so the test can compare the three. The callee's URL travels in the
/// state, not the environment: `set_var` is `unsafe` in edition 2024 and this workspace forbids
/// `unsafe` outright.
async fn caller(State((client, url)): State<(TracedClient, String)>) -> Result<String, StatusCode> {
    let own = current_trace_id();
    // The seam a generated client uses: it builds its own request, so the authorizer is what
    // carries the context.
    let authorizer = trace_id_in(&trace_headers());
    let body = client
        .post(format!("{url}/callee"))
        .send()
        .await
        .map_err(|_| StatusCode::BAD_GATEWAY)?
        .text()
        .await
        .map_err(|_| StatusCode::BAD_GATEWAY)?;
    Ok(format!("{own}|{authorizer}|{body}"))
}

/// Call `/caller` with an optional inbound `traceparent`; returns `(own, authorizer, received)`.
async fn call(caller_url: &str, inbound: Option<&str>) -> (String, String, String) {
    let mut request = reqwest::Client::new().get(format!("{caller_url}/caller"));
    if let Some(inbound) = inbound {
        request = request.header("traceparent", inbound);
    }
    let response = request.send().await.expect("the caller answers");
    assert_eq!(response.status(), 200);
    let body = response.text().await.expect("a body");
    let mut parts = body.split('|');
    let own = parts.next().expect("own").to_owned();
    let authorizer = parts.next().expect("authorizer").to_owned();
    let received = parts.next().expect("received").to_owned();
    (own, authorizer, received)
}

/// Serve `router` on a loopback port, with the layers every service gets.
async fn serve(router: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("a loopback port");
    let base = format!(
        "http://{}",
        listener.local_addr().expect("the bound address")
    );
    tokio::spawn(serve_listener(router, listener, pending()));
    base
}

#[tokio::test]
async fn a_trace_id_crosses_a_call_boundary_through_traced_client() {
    telemetry_once().await;

    let callee_url = serve(Router::new().route("/callee", post(callee))).await;
    let caller_url = serve(Router::new().route("/caller", get(caller)).with_state((
        TracedClient::new(reqwest::Client::new()),
        callee_url.clone(),
    )))
    .await;

    // A call with no inbound traceparent starts a trace of its own, and the callee joins it.
    let (own, authorizer, received) = call(&caller_url, None).await;
    assert_ne!(own, "none", "the caller runs in a span");
    assert_eq!(
        authorizer, own,
        "the authorizer a generated client uses carries the same trace id (ANR-1585)"
    );
    assert_eq!(
        received, own,
        "the callee must receive the caller's own trace id"
    );

    // A request that enters with a traceparent runs in **that** trace: the request span is its
    // child, so both services work under the caller's trace id (ANR-1497).
    const INBOUND: &str = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
    const INBOUND_TRACE: &str = "4bf92f3577b34da6a3ce929d0e0e4736";
    let (own, authorizer, received) = call(&caller_url, Some(INBOUND)).await;
    assert_eq!(
        own, INBOUND_TRACE,
        "the request span must continue the caller's trace"
    );
    assert_eq!(
        authorizer, INBOUND_TRACE,
        "and the authorizer must hand over that trace id too"
    );
    assert_eq!(
        received, INBOUND_TRACE,
        "and the callee must be handed the same trace id"
    );

    // And a call outside any span invents nothing: neither the wrapper nor the authorizer.
    assert!(
        trace_headers().is_empty(),
        "no span, no traceparent for a generated client either"
    );
    let answer = TracedClient::new(reqwest::Client::new())
        .post(format!("{callee_url}/callee"))
        .send()
        .await
        .expect("the callee answers")
        .text()
        .await
        .expect("a body");
    assert_eq!(
        answer, "none",
        "a request outside any span carries no traceparent"
    );
}
