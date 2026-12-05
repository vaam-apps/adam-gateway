//! The gateway over real sockets against a local stub provider: pass-through, streaming, usage,
//! errors, the budget gate, identity. No test reaches the network. The compact stream is `compact.rs`.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "common.rs"]
mod common;

use std::sync::Arc;
use std::time::Duration;

use adam_gateway::budget::{BudgetDecision, BudgetMode, BudgetUnavailable};
use adam_gateway::testkit::{FailingUsageSink, FixedBudget};
use common::{Options, PROVIDER_KEY, start};
use futures_util::StreamExt as _;
use serde_json::{Value, json};

fn paths(value: &Value, prefix: &str, out: &mut Vec<String>) {
    match value {
        Value::Object(map) => {
            for (key, inner) in map {
                paths(inner, &format!("{prefix}/{key}"), out);
            }
        }
        _ => out.push(prefix.to_owned()),
    }
}

#[tokio::test]
async fn the_model_list_has_every_field_of_an_openrouter_entry() {
    let harness = start(Options::default()).await;
    let list: Value = harness
        .client
        .get(format!("{}/openai/v1/models", harness.base))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(list["object"], "list");
    let ours = &list["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == "m-json")
        .unwrap()
        .clone();
    let theirs: Value =
        serde_json::from_str(include_str!("fixtures/openrouter-model-entry.json")).unwrap();
    let (mut want, mut have) = (Vec::new(), Vec::new());
    paths(&theirs, "", &mut want);
    paths(ours, "", &mut have);
    for path in &want {
        assert!(have.contains(path), "the list lacks {path}; has {have:?}");
    }
    // OpenAI's own fields too, so an OpenAI client reads the same list.
    for key in ["object", "created", "owned_by"] {
        assert!(ours.get(key).is_some(), "{key}");
    }
    // The shapes: prices are decimal strings in USD per token.
    assert_eq!(ours["pricing"]["prompt"], "0.0000003900");
    assert_eq!(ours["pricing"]["input_cache_read"], "0.0000000117");
    assert_eq!(ours["pricing"]["completion"], "0.0000011700");
    assert_eq!(ours["context_length"], 262_144);
    assert_eq!(ours["top_provider"]["max_completion_tokens"], 16_384);
    assert_eq!(ours["architecture"]["input_modalities"], json!(["text"]));
    // The alias `/v1/models/info` is gone (the owner, 2026-11-30): only `/v1/models` and `/v1/models/{id}`.
    let info = harness
        .client
        .get(format!("{}/openai/v1/models/info", harness.base))
        .send()
        .await
        .unwrap();
    assert_eq!(info.status(), 404);
    // One model by id, the same body as its entry in the list.
    let one = harness
        .client
        .get(format!("{}/openai/v1/models/m-json", harness.base))
        .send()
        .await
        .unwrap();
    assert_eq!(one.status(), 200);
    let one: Value = one.json().await.unwrap();
    assert_eq!(&one, ours);
}

#[tokio::test]
async fn an_unknown_model_is_a_404_in_openais_error_shape() {
    let harness = start(Options::default()).await;
    let response = harness
        .post(
            "/openai/v1/responses",
            &json!({"model": "nope", "input": "hi"}),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 404);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["error"]["code"], "model_not_found");
    assert_eq!(body["error"]["type"], "invalid_request_error");
    assert_eq!(body["error"]["param"], "model");
    assert!(body["error"]["message"].as_str().unwrap().contains("nope"));
    assert!(
        harness.stub.seen.lock().await.is_empty(),
        "nothing went upstream"
    );
    let unknown = harness
        .client
        .get(format!("{}/openai/v1/models/nope", harness.base))
        .send()
        .await
        .unwrap();
    assert_eq!(unknown.status(), 404);
}

#[tokio::test]
async fn a_request_with_no_identity_is_refused_401() {
    let harness = start(Options::default()).await;
    let response = harness
        .client
        .post(format!("{}/openai/v1/responses", harness.base))
        .json(&json!({"model": "m-json", "input": "hi"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 401);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["error"]["code"], "missing_identity");
    // The old header names, a run id and the edge's person without its verified mark are not an identity.
    for (name, value) in [
        ("x-account-id", "acc_1"),
        ("x-run-id", "run_1"),
        ("x-edge-sub", "acc_1"),
    ] {
        let response = harness
            .client
            .post(format!("{}/openai/v1/responses", harness.base))
            .header(name, value)
            .json(&json!({"model": "m-json", "input": "hi"}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 401, "{name}");
    }
    // An Authorization header is not an identity here: the gateway authenticates nobody.
    let with_bearer = harness
        .client
        .post(format!("{}/openai/v1/responses", harness.base))
        .bearer_auth("eyJ.fake.jwt")
        .json(&json!({"model": "m-json", "input": "hi"}))
        .send()
        .await
        .unwrap();
    assert_eq!(with_bearer.status(), 401);
    assert!(harness.stub.seen.lock().await.is_empty());
}

#[tokio::test]
async fn a_responses_json_call_is_passed_through_and_its_usage_recorded() {
    let harness = start(Options::default()).await;
    let response = harness
        .post(
            "/openai/v1/responses",
            &json!({"model": "m-json", "input": "hi", "max_output_tokens": 50}),
        )
        .header("authorization", "Bearer the-callers-own-token")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["id"], "resp_abc");

    let seen = harness.stub.seen.lock().await.clone();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].path, "/responses");
    // The provider's own name for the model; the rest of the body as sent.
    assert_eq!(seen[0].body["model"], "json-model");
    assert_eq!(seen[0].body["max_output_tokens"], 50);
    // The provider's key replaced the caller's Authorization, and no identity header went upstream.
    assert_eq!(
        seen[0].headers["authorization"],
        format!("Bearer {PROVIDER_KEY}")
    );
    assert!(
        seen[0]
            .headers
            .keys()
            .all(|name| !name.starts_with("x-edge-"))
    );

    let events = harness.usage.wait_for(1).await;
    assert_eq!(events.len(), 1);
    let event = &events[0];
    assert_eq!(
        (event.account_id.as_str(), event.azp.as_deref()),
        ("acc_test", Some("phone"))
    );
    assert_eq!(
        (event.model.as_str(), event.operation),
        ("m-json", "responses")
    );
    assert_eq!(
        (
            event.prompt_tokens,
            event.completion_tokens,
            event.total_tokens
        ),
        (1000, 500, 1500)
    );
    assert_eq!(
        (event.cached_tokens, event.reasoning_tokens),
        (400, Some(120))
    );
    // The gateway states facts and no price: the provider, the timings, and no cost field at all.
    assert_eq!(event.provider, "stub");
    assert!(
        event.first_token_ms.is_none(),
        "a whole answer has no first-token time"
    );
    let json = serde_json::to_value(event).unwrap();
    assert!(
        json.as_object()
            .unwrap()
            .keys()
            .all(|key| !key.contains("cost")),
        "{json}"
    );
    assert!(!event.event_id.is_empty());
}

#[tokio::test]
async fn a_streamed_answer_is_not_held_back_and_its_final_usage_is_recorded() {
    let harness = start(Options::default()).await;
    let response = harness
        .post(
            "/openai/v1/responses",
            &json!({"model": "m-stream", "input": "hi", "stream": true}),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert!(
        response.headers()["content-type"]
            .to_str()
            .unwrap()
            .starts_with("text/event-stream")
    );
    let mut stream = response.bytes_stream();
    // The stub sends its first event and then WAITS for the gate. If the gateway buffered the body,
    // this read would never return and the test would time out.
    let first = tokio::time::timeout(Duration::from_secs(5), stream.next())
        .await
        .expect("first chunk before the stream ends")
        .unwrap()
        .unwrap();
    assert!(
        std::str::from_utf8(&first)
            .unwrap()
            .contains("response.created")
    );
    assert!(
        harness.usage.events().await.is_empty(),
        "nothing is recorded before the answer is complete"
    );
    harness.stub.gate.notify_one();
    let mut rest = Vec::new();
    while let Some(chunk) = stream.next().await {
        rest.extend_from_slice(&chunk.unwrap());
    }
    assert!(
        std::str::from_utf8(&rest)
            .unwrap()
            .contains("response.completed")
    );
    let events = harness.usage.wait_for(1).await;
    assert_eq!(events.len(), 1);
    assert_eq!(
        (events[0].prompt_tokens, events[0].completion_tokens),
        (1000, 500)
    );
    assert!(
        events[0].first_token_ms.is_some(),
        "a streamed answer has a first-token time"
    );
    assert_eq!(events[0].operation, "responses");
}

#[tokio::test]
async fn a_caller_that_leaves_after_the_usage_is_still_recorded() {
    let harness = start(Options::default()).await;
    let response = harness
        .post(
            "/openai/v1/responses",
            &json!({"model": "m-stream", "input": "hi", "stream": true}),
        )
        .send()
        .await
        .unwrap();
    let mut stream = response.bytes_stream();
    let _ = stream.next().await;
    harness.stub.gate.notify_one();
    // Read until the completed event, then drop the connection without reading the end.
    let mut seen = String::new();
    while let Some(chunk) = stream.next().await {
        seen.push_str(std::str::from_utf8(&chunk.unwrap()).unwrap());
        if seen.contains("response.completed") {
            break;
        }
    }
    drop(stream);
    let events = harness.usage.wait_for(1).await;
    assert_eq!(events.len(), 1);
}

#[tokio::test]
async fn a_providers_own_error_is_passed_through_and_not_metered() {
    let harness = start(Options::default()).await;
    let response = harness
        .post(
            "/openai/v1/responses",
            &json!({"model": "m-fail", "input": "hi"}),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 429);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["error"]["message"], "slow down");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(harness.usage.events().await.is_empty());
}

#[tokio::test]
async fn a_model_whose_provider_does_not_speak_the_wire_is_a_400() {
    let harness = start(Options {
        wires: vec![],
        ..Options::default()
    })
    .await;
    let response = harness
        .post(
            "/openai/v1/responses",
            &json!({"model": "m-json", "input": "hi"}),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 400);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["error"]["code"], "endpoint_not_supported_for_model");
    assert!(harness.stub.seen.lock().await.is_empty());
}

#[tokio::test]
async fn a_body_that_is_not_a_json_object_with_a_model_is_a_400() {
    let harness = start(Options::default()).await;
    for body in [json!("text"), json!({"input": "no model"}), json!([1])] {
        let response = harness
            .post("/openai/v1/responses", &body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 400, "{body}");
    }
}

#[tokio::test]
async fn the_budget_enforces_and_fails_closed() {
    let exhausted: Arc<dyn adam_gateway::budget::BudgetSource> =
        Arc::new(FixedBudget(Ok(BudgetDecision::Exhausted)));
    let unknown: Arc<dyn adam_gateway::budget::BudgetSource> =
        Arc::new(FixedBudget(Err(BudgetUnavailable)));
    let allowed: Arc<dyn adam_gateway::budget::BudgetSource> =
        Arc::new(FixedBudget(Ok(BudgetDecision::Allowed)));
    let call = json!({"model": "m-json", "input": "hi"});
    for (mode, source, want) in [
        (BudgetMode::Enforce, exhausted, 402),
        (BudgetMode::Enforce, unknown, 503),
        (BudgetMode::Enforce, allowed, 200),
    ] {
        let harness = start(Options {
            budget: Some((mode, source)),
            ..Options::default()
        })
        .await;
        let response = harness
            .post("/openai/v1/responses", &call)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), want, "{mode:?}");
        if want == 402 {
            let body: Value = response.json().await.unwrap();
            assert_eq!(body["error"]["code"], "budget_exhausted");
            assert_eq!(body["error"]["type"], "insufficient_quota");
        }
        if want >= 400 {
            assert!(
                harness.stub.seen.lock().await.is_empty(),
                "a refused call never reaches the provider"
            );
        }
    }
}

#[tokio::test]
async fn a_failing_usage_sink_never_fails_the_call() {
    let harness = start(Options {
        usage: Some(Arc::new(FailingUsageSink)),
        ..Options::default()
    })
    .await;
    let response = harness
        .post(
            "/openai/v1/responses",
            &json!({"model": "m-json", "input": "hi"}),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
}

#[tokio::test]
async fn the_probes_answer() {
    let harness = start(Options::default()).await;
    for path in ["/healthz", "/readyz"] {
        let response = harness
            .client
            .get(format!("{}{path}", harness.base))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200, "{path}");
    }
}

/// `listen.basePath`: the model list and the calls answer under it and nowhere else; the probes
/// stay at the root.
#[tokio::test]
async fn under_a_base_path_the_surface_moves_and_the_probes_stay() {
    let harness = start(Options {
        base_path: adam_service::base_path::BasePath::parse("/llm").unwrap(),
        ..Options::default()
    })
    .await;
    let get = |path: &str| {
        let url = format!("{}{path}", harness.base);
        let client = harness.client.clone();
        async move { client.get(url).send().await.unwrap().status() }
    };
    assert_eq!(get("/llm/openai/v1/models").await, 200);
    assert_eq!(get("/llm/openai/v1/models/m-json").await, 200);
    assert_eq!(
        get("/openai/v1/models").await,
        404,
        "no alias at the old path"
    );
    assert_eq!(get("/v1/models").await, 404);
    assert_eq!(get("/healthz").await, 200);
    assert_eq!(get("/readyz").await, 200);
    assert_eq!(get("/llm/readyz").await, 404);

    let answer = harness
        .post(
            "/llm/openai/v1/responses",
            &json!({"model": "m-json", "input": "hi"}),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(answer.status(), 200);
    let old = harness
        .post(
            "/openai/v1/responses",
            &json!({"model": "m-json", "input": "hi"}),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(old.status(), 404);
}

/// Each surface has its own prefix and none is at the bare root: the default is `/openai/v1`, a
/// deployment may choose another, and the bare `/v1/...` of the first version answers 404.
#[tokio::test]
async fn the_openai_surface_has_its_own_prefix() {
    let harness = start(Options::default()).await;
    let status = |path: &str| {
        let url = format!("{}{path}", harness.base);
        let client = harness.client.clone();
        async move { client.get(url).send().await.unwrap().status() }
    };
    assert_eq!(status("/openai/v1/models").await, 200);
    assert_eq!(
        status("/v1/models").await,
        404,
        "no surface at the bare root"
    );
    let old = harness
        .post("/v1/responses", &json!({"model": "m-json", "input": "hi"}))
        .send()
        .await
        .unwrap();
    assert_eq!(old.status(), 404);

    let moved = start(Options {
        surfaces: adam_gateway::api::Surfaces {
            openai: adam_service::base_path::BasePath::parse("/oai").unwrap(),
            ..adam_gateway::api::Surfaces::default()
        },
        ..Options::default()
    })
    .await;
    let answer = moved
        .post("/oai/responses", &json!({"model": "m-json", "input": "hi"}))
        .send()
        .await
        .unwrap();
    assert_eq!(answer.status(), 200);
    let list = moved
        .client
        .get(format!("{}/oai/models/m-json", moved.base))
        .send()
        .await
        .unwrap();
    assert_eq!(list.status(), 200);
}

#[tokio::test]
async fn a_tool_call_the_model_could_not_close_is_a_non_retryable_model_output_error() {
    let harness = start(Options {
        models: Some(vec![common::entry("m-bad", "badargs-model", &["text"])]),
        ..Options::default()
    })
    .await;
    let response = harness
        .post(
            "/openai/v1/responses",
            &json!({"model": "m-bad", "input": "hi"}),
        )
        .send()
        .await
        .unwrap();
    // A 4xx: the caller's retry policy does not resend a 5xx-looking failure of the model's own writing.
    assert_eq!(response.status(), 422);
    let text = response.text().await.unwrap();
    assert!(
        !text.contains("SECRET-MODEL-TEXT"),
        "the model's text is not echoed: {text}"
    );
    let body: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(body["error"]["code"], "model_output_invalid");
    assert_eq!(body["error"]["retryable"], false);
}

#[tokio::test]
async fn a_long_error_body_of_a_provider_is_cut_before_the_caller_sees_it() {
    let harness = start(Options {
        models: Some(vec![common::entry("m-huge", "hugeerr-model", &["text"])]),
        ..Options::default()
    })
    .await;
    let response = harness
        .post(
            "/openai/v1/responses",
            &json!({"model": "m-huge", "input": "hi"}),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 500);
    let text = response.text().await.unwrap();
    assert!(text.len() < 1024, "{}", text.len());
    let body: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(body["error"]["code"], "provider_refused");
}
