//! An Anthropic model on Google Cloud Vertex AI behind the Responses front door (`upstreamWire: anthropic_vertex`, epic #50,
//! story 3). A local stub plays both Google's token endpoint and Vertex's Anthropic endpoint; the service account key is
//! made up in the test, and nothing leaves loopback. The translation is the Anthropic one (`tests/anthropic.rs`); this file
//! checks the transport: the path, the bearer token, `anthropic_version` in the body, and the token's reuse.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "common.rs"]
mod common;

use std::time::Duration;

use adam_gateway::anthropic::AnthropicSettings;
use adam_gateway::catalogue::ModelEntry;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use common::{Harness, Options, entry, start, start_stub};
use serde_json::{Value, json};

const PREDICT: &str = "/v1/projects/example-project/locations/us-east5/publishers/anthropic/models";

fn models() -> Vec<ModelEntry> {
    ["stream", "json", "fail"]
        .iter()
        .map(|n| entry(&format!("m-{n}"), &format!("{n}-model"), &["text"]))
        .collect()
}

/// A gateway whose provider is on Vertex AI, its token and Vertex endpoints a stub of its own; `stub` is that stub.
async fn vertex() -> Harness {
    let (stub, addr) = start_stub().await;
    let mut harness = start(Options {
        provider: Some(common::vertex_provider(
            addr,
            "us-east5",
            AnthropicSettings::default(),
        )),
        models: Some(models()),
        ..Options::default()
    })
    .await;
    harness.stub = stub;
    harness
}

async fn create(gw: &Harness, model: &str) -> reqwest::Response {
    gw.post(
        "/openai/v1/responses",
        &json!({"model": model, "instructions": "be brief", "input": "hi"}),
    )
    .send()
    .await
    .unwrap()
}

#[tokio::test]
async fn the_call_goes_to_stream_raw_predict_with_the_bearer_token_and_the_vertex_version() {
    let gw = vertex().await;
    let response = create(&gw, "m-json").await;
    assert_eq!(response.status(), 200);
    let whole: Value = response.json().await.unwrap();
    assert_eq!(whole["output"][0]["content"][0]["text"], "the answer");
    assert_eq!(whole["usage"]["input_tokens"], 1000);
    assert_eq!(
        whole["usage"]["input_tokens_details"]["cache_write_tokens"],
        100
    );
    let usage = gw.usage.wait_for(1).await;
    assert_eq!(usage[0].cache_write_tokens, 100);

    let seen = gw.stub.seen.lock().await.clone();
    assert_eq!(seen.len(), 2, "{seen:?}");
    // First the token: the JWT bearer grant, an RS256 assertion for the cloud-platform scope.
    assert_eq!(seen[0].path, "/token");
    assert_eq!(
        seen[0].body["grant_type"],
        "urn:ietf:params:oauth:grant-type:jwt-bearer"
    );
    let assertion = seen[0].body["assertion"].as_str().unwrap();
    let parts: Vec<&str> = assertion.split('.').collect();
    assert_eq!(parts.len(), 3);
    let header: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[0]).unwrap()).unwrap();
    assert_eq!(header["alg"], "RS256");
    assert_eq!(header["kid"], "test-key-1");
    let claims: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[1]).unwrap()).unwrap();
    assert_eq!(
        claims["iss"],
        "gateway@example-project.iam.gserviceaccount.com"
    );
    assert_eq!(
        claims["scope"],
        "https://www.googleapis.com/auth/cloud-platform"
    );
    assert!(claims["aud"].as_str().unwrap().ends_with("/token"));
    assert_eq!(
        claims["exp"].as_u64().unwrap() - claims["iat"].as_u64().unwrap(),
        3600
    );

    // Then the call: the model in the path, the token as a bearer, the version in the body.
    let call = &seen[1];
    assert_eq!(call.path, format!("{PREDICT}/json-model:streamRawPredict"));
    assert_eq!(call.headers["authorization"], "Bearer vertex-token-1");
    assert_eq!(call.body["anthropic_version"], "vertex-2023-10-16");
    assert!(call.body.get("model").is_none(), "{:?}", call.body);
    assert_eq!(call.body["stream"], true);
    assert_eq!(call.body["max_tokens"], 8192);
    assert_eq!(call.body["system"], "be brief");
    // Nothing of the direct Anthropic transport, nothing of the caller's identity.
    for absent in ["anthropic-version", "x-api-key", "x-account-id"] {
        assert!(!call.headers.contains_key(absent), "{absent}");
    }
}

#[tokio::test]
async fn the_token_is_reused_by_later_calls_and_streams_reach_the_caller() {
    let gw = vertex().await;
    assert_eq!(create(&gw, "m-json").await.status(), 200);
    gw.stub.gate.notify_one();
    let body = gw
        .post(
            "/openai/v1/responses",
            &json!({"model": "m-stream", "input": "hi", "stream": true}),
        )
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(body.contains("event: response.completed"), "{body}");
    let seen = gw.stub.seen.lock().await.clone();
    let tokens = seen.iter().filter(|s| s.path == "/token").count();
    assert_eq!(tokens, 1, "one token for both calls");
    let last = seen.last().unwrap();
    assert_eq!(
        last.path,
        format!("{PREDICT}/stream-model:streamRawPredict")
    );
    assert_eq!(last.headers["authorization"], "Bearer vertex-token-1");
}

#[tokio::test]
async fn a_token_vertex_refuses_is_dropped_and_the_next_call_gets_a_new_one() {
    let gw = vertex().await;
    assert_eq!(create(&gw, "m-json").await.status(), 200);
    // Google stops taking the kept token (a rotated key): the stub now expects a token it has not issued yet.
    gw.stub
        .tokens
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(create(&gw, "m-json").await.status(), 401);
    // The refusal dropped the token: the next call asks for a new one, and it is taken.
    assert_eq!(create(&gw, "m-json").await.status(), 200);
    let seen = gw.stub.seen.lock().await.clone();
    assert_eq!(seen.iter().filter(|s| s.path == "/token").count(), 2);
    assert_eq!(
        seen.last().unwrap().headers["authorization"],
        "Bearer vertex-token-3"
    );
}

#[tokio::test]
async fn an_anthropic_error_from_vertex_is_reshaped_keeps_its_status_and_is_not_metered() {
    let gw = vertex().await;
    let response = create(&gw, "m-fail").await;
    assert_eq!(response.status(), 429);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["error"]["type"], "rate_limit_error");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(gw.usage.events().await.is_empty());
}
