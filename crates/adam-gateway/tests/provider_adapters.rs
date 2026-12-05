//! The named Chat Completions providers behind the Responses front door (ADR-AG-0005): `upstreamWire: deepinfra`,
//! `openrouter`, `fireworks`, `together` and `mistral`. A local stub answers `POST /chat/completions` with the fixtures
//! under `tests/fixtures/chat/<provider>/`, cut across network reads at odd places. It checks what goes up (each
//! provider's names for the output limit, the effort and the usage option, the bearer key, no caller identity) and that
//! what comes back reads the same whatever the provider: text, reasoning, tool calls, usage, finish, errors.
//!
//! The fixtures are built from the examples and schemas in each provider's documentation (read 2026-12-05, cited in each
//! adapter's module documentation), not captured from a live call. No call leaves the machine.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "common.rs"]
mod common;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use adam_gateway::catalogue::ModelEntry;
use adam_gateway::chat::ChatAdapter;
use adam_gateway::provider::ModelProvider;
use adam_gateway::provider_chat::ChatUpstream;
use adam_gateway::provider_deepinfra::DeepInfra;
use adam_gateway::provider_fireworks::Fireworks;
use adam_gateway::provider_mistral::Mistral;
use adam_gateway::provider_openrouter::OpenRouter;
use adam_gateway::provider_together::Together;
use adam_gateway::wire::Wire;
use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use common::{Harness, Options, entry, start};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::Mutex;

const KEY: &str = "named-provider-key-for-the-stub";

/// One request the stub received: its path, its headers and its JSON body.
#[derive(Clone, Debug)]
struct Seen {
    path: String,
    headers: HeaderMap,
    body: Value,
}

#[derive(Default)]
struct Stub {
    seen: Mutex<Vec<Seen>>,
}

fn fixture(provider: &str, name: &str) -> Option<Vec<u8>> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/chat")
        .join(provider)
        .join(name);
    std::fs::read(path).ok()
}

/// `bytes` as a body that arrives in reads of 7 bytes: most SSE lines are split, some inside `data:`.
fn in_pieces(bytes: Vec<u8>) -> Body {
    let pieces: Vec<Result<Bytes, std::io::Error>> = bytes
        .chunks(7)
        .map(|c| Ok(Bytes::copy_from_slice(c)))
        .collect();
    Body::from_stream(futures_util::stream::iter(pieces))
}

/// The stub serves `/{provider}/chat/completions`; the request's `model` names the fixture: `answer`, `tools`,
/// `midstream-error` (an SSE file), or `error-<status>` (a JSON body sent with that status).
async fn handle(stub: Arc<Stub>, uri: Uri, headers: HeaderMap, body: Bytes) -> Response {
    let path = uri.path().to_owned();
    let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    stub.seen.lock().await.push(Seen {
        path: path.clone(),
        headers,
        body: body.clone(),
    });
    let Some(provider) = path
        .strip_prefix('/')
        .and_then(|p| p.strip_suffix("/chat/completions"))
    else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let name = body["model"].as_str().unwrap_or_default();
    if let Some(status) = name.strip_prefix("error-") {
        let Some(bytes) = fixture(provider, &format!("{name}.json")) else {
            return StatusCode::NOT_FOUND.into_response();
        };
        let status = StatusCode::from_u16(status.parse().unwrap()).unwrap();
        return (status, [("content-type", "application/json")], bytes).into_response();
    }
    match fixture(provider, &format!("{name}.sse")) {
        Some(bytes) => ([("content-type", "text/event-stream")], in_pieces(bytes)).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn start_chat_stub() -> (Arc<Stub>, String) {
    let stub = Arc::new(Stub::default());
    let served = Arc::clone(&stub);
    let app = axum::Router::new().fallback(move |uri: Uri, headers: HeaderMap, body: Bytes| {
        handle(Arc::clone(&served), uri, headers, body)
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (stub, base)
}

fn models() -> Vec<ModelEntry> {
    [
        "answer",
        "tools",
        "midstream-error",
        "error-400",
        "error-401",
        "error-422",
        "error-429",
    ]
    .iter()
    .map(|n| entry(&format!("m-{n}"), n, &["text"]))
    .collect()
}

/// The gateway with `adapter` in front of the stub's `/{provider}` fixtures.
async fn named<A: ChatAdapter>(provider: &str, adapter: A) -> (Harness, Arc<Stub>) {
    let (stub, base) = start_chat_stub().await;
    let upstream = ChatUpstream::with_adapter(
        "stub".to_owned(),
        &format!("{base}/{provider}"),
        vec![Wire::Responses],
        Some(KEY.to_owned()),
        "openai".to_owned(),
        Duration::from_secs(10),
        adapter,
    )
    .unwrap();
    assert_eq!(upstream.upstream_wire(), adapter_wire(provider));
    let harness = start(Options {
        provider: Some(Arc::new(upstream)),
        models: Some(models()),
        ..Options::default()
    })
    .await;
    (harness, stub)
}

fn adapter_wire(provider: &str) -> adam_gateway::provider::UpstreamWire {
    use adam_gateway::provider::UpstreamWire as W;
    match provider {
        "deepinfra" => W::DeepInfra,
        "openrouter" => W::OpenRouter,
        "fireworks" => W::Fireworks,
        "together" => W::Together,
        "mistral" => W::Mistral,
        other => panic!("no wire for {other}"),
    }
}

/// Each provider's gateway, in the order of the tables below.
async fn every_provider() -> Vec<(&'static str, Harness, Arc<Stub>)> {
    let mut all = Vec::new();
    let (h, s) = named("deepinfra", DeepInfra).await;
    all.push(("deepinfra", h, s));
    let (h, s) = named("openrouter", OpenRouter).await;
    all.push(("openrouter", h, s));
    let (h, s) = named("fireworks", Fireworks).await;
    all.push(("fireworks", h, s));
    let (h, s) = named("together", Together).await;
    all.push(("together", h, s));
    let (h, s) = named("mistral", Mistral).await;
    all.push(("mistral", h, s));
    all
}

async fn whole(gw: &Harness, request: Value) -> Value {
    gw.post("/openai/v1/responses", &request)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap()
}

#[tokio::test]
async fn each_provider_gets_its_own_names_for_the_limit_the_effort_and_the_usage_option() {
    for (provider, gw, stub) in every_provider().await {
        let response = gw
            .post(
                "/openai/v1/responses",
                &json!({"model": "m-answer", "instructions": "be brief", "input": "hi",
                    "max_output_tokens": 77, "reasoning": {"effort": "high"}}),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200, "{provider}");
        let seen = stub.seen.lock().await.clone();
        assert_eq!(seen.len(), 1, "{provider}");
        assert_eq!(seen[0].path, format!("/{provider}/chat/completions"));
        assert_eq!(seen[0].headers["authorization"], format!("Bearer {KEY}"));
        for header in [
            "x-account-id",
            "x-edge-verified",
            "http-referer",
            "x-openrouter-title",
        ] {
            assert!(!seen[0].headers.contains_key(header), "{provider} {header}");
        }
        let body = &seen[0].body;
        assert_eq!(body["model"], "answer", "{provider}");
        assert_eq!(body["stream"], true, "{provider}");
        assert_eq!(
            body["messages"][0],
            json!({"role": "system", "content": "be brief"})
        );
        assert_eq!(body["max_tokens"], 77, "{provider}: {body}");
        assert!(body.get("max_completion_tokens").is_none(), "{provider}");
        match provider {
            "openrouter" => {
                assert_eq!(body["reasoning"], json!({"effort": "high"}));
                assert!(body.get("reasoning_effort").is_none());
            }
            _ => {
                assert_eq!(body["reasoning_effort"], "high", "{provider}");
                assert!(body.get("reasoning").is_none(), "{provider}");
            }
        }
        // Only DeepInfra documents `stream_options`; Mistral refuses a field it does not know with a 422.
        assert_eq!(
            body.get("stream_options").is_some(),
            provider == "deepinfra",
            "{provider}: {body}"
        );
    }
}

#[tokio::test]
async fn every_provider_s_answer_reads_as_the_same_text_reasoning_and_usage() {
    // (provider, the reasoning text, the reasoning count, the cache-write count). DeepInfra and OpenRouter report cache
    // writes; the shared Responses renderer carries them into the answer's `usage` and so into the usage record.
    let wanted = [
        ("deepinfra", "let me think", None, 100),
        ("openrouter", "let me think", Some(120), 100),
        ("fireworks", "let me think", Some(120), 0),
        ("together", "let me think", Some(120), 0),
        ("mistral", "let me think", None, 0),
    ];
    for ((provider, gw, _), (name, thought, reasoning, written)) in
        every_provider().await.into_iter().zip(wanted)
    {
        assert_eq!(provider, name);
        let answer = whole(&gw, json!({"model": "m-answer", "input": "hi"})).await;
        assert_eq!(answer["status"], "completed", "{provider}: {answer}");
        let output = answer["output"].as_array().unwrap();
        let text: String = output
            .iter()
            .filter(|i| i["type"] == "message")
            .flat_map(|i| i["content"].as_array().unwrap().clone())
            .filter_map(|c| c["text"].as_str().map(str::to_owned))
            .collect();
        assert_eq!(text, "the answer", "{provider}: {answer}");
        let summary: String = output
            .iter()
            .filter(|i| i["type"] == "reasoning")
            .flat_map(|i| i["summary"].as_array().unwrap().clone())
            .filter_map(|c| c["text"].as_str().map(str::to_owned))
            .collect();
        assert_eq!(summary, thought, "{provider}: {answer}");
        assert_eq!(answer["usage"]["input_tokens"], 1000, "{provider}");
        assert_eq!(answer["usage"]["output_tokens"], 200, "{provider}");
        assert_eq!(
            answer["usage"]["input_tokens_details"]["cached_tokens"], 400,
            "{provider}"
        );
        // A provider that reports no cache write has no such key: the count is never invented.
        assert_eq!(
            answer["usage"]["input_tokens_details"]
                .get("cache_write_tokens")
                .and_then(Value::as_u64),
            (written > 0).then_some(written),
            "{provider}"
        );

        let usage = gw.usage.wait_for(1).await;
        assert_eq!(usage.len(), 1, "{provider}");
        assert_eq!(
            (
                usage[0].prompt_tokens,
                usage[0].cached_tokens,
                usage[0].cache_write_tokens,
                usage[0].completion_tokens,
                usage[0].reasoning_tokens,
            ),
            (1000, 400, written, 200, reasoning),
            "{provider}"
        );

        let sse = gw
            .post(
                "/openai/v1/responses",
                &json!({"model": "m-answer", "input": "hi", "stream": true}),
            )
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        for event in [
            "event: response.reasoning_summary_text.delta",
            "event: response.output_text.delta",
            "event: response.completed",
        ] {
            assert!(sse.contains(event), "{provider} {event}: {sse}");
        }
    }
}

#[tokio::test]
async fn every_provider_s_tool_calls_read_as_function_calls() {
    for (provider, gw, _) in every_provider().await {
        let answer = whole(
            &gw,
            json!({"model": "m-tools", "input": "weather?", "tools": [{"type": "function", "name": "get_weather",
                "parameters": {"type": "object", "properties": {"city": {"type": "string"}}}}]}),
        )
        .await;
        assert_eq!(answer["status"], "completed", "{provider}: {answer}");
        let calls: Vec<&Value> = answer["output"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|i| i["type"] == "function_call")
            .collect();
        let first = calls
            .first()
            .unwrap_or_else(|| panic!("{provider}: {answer}"));
        assert_eq!(first["name"], "get_weather", "{provider}");
        let arguments: Value = serde_json::from_str(first["arguments"].as_str().unwrap()).unwrap();
        assert_eq!(arguments, json!({"city": "Paris"}), "{provider}");
        // Mistral's two calls both say index 0, with their arguments as objects: the ids tell them apart.
        if provider == "mistral" {
            assert_eq!(calls.len(), 2, "{answer}");
            assert_eq!(
                (first["call_id"].clone(), calls[1]["name"].clone()),
                (json!("abc123xyz"), json!("get_time"))
            );
        } else {
            assert_eq!(calls.len(), 1, "{provider}: {answer}");
            assert_eq!(first["call_id"], "call_1", "{provider}");
        }
    }
}

#[tokio::test]
async fn each_provider_s_error_keeps_its_status_and_reads_as_openai_s() {
    // (provider, fixture, status, type, code, message)
    let cases = [
        (
            "deepinfra",
            "m-error-429",
            429,
            "invalid_request_error",
            json!("engine_overloaded"),
            "Model busy, retry later",
        ),
        (
            "deepinfra",
            "m-error-422",
            422,
            "invalid_request_error",
            Value::Null,
            "Input should be 'system', 'user', 'assistant' or 'tool'",
        ),
        (
            "openrouter",
            "m-error-429",
            429,
            "rate_limit_error",
            json!("rate_limit_exceeded"),
            "Rate limit exceeded",
        ),
        (
            "fireworks",
            "m-error-400",
            400,
            "invalid_request_error",
            json!("invalid_request_error"),
            "The prompt is too long.",
        ),
        (
            "together",
            "m-error-429",
            429,
            "rate_limit",
            json!("rate_limit_exceeded"),
            "Rate limit reached for this model.",
        ),
        (
            "mistral",
            "m-error-429",
            429,
            "rate_limited",
            json!("1300"),
            "Rate limit exceeded",
        ),
        (
            "mistral",
            "m-error-401",
            401,
            "authentication_error",
            Value::Null,
            "Invalid API Key",
        ),
    ];
    let gateways = every_provider().await;
    for (provider, model, status, kind, code, message) in cases {
        let (_, gw, _) = gateways.iter().find(|(p, ..)| *p == provider).unwrap();
        let response = gw
            .post(
                "/openai/v1/responses",
                &json!({"model": model, "input": "hi", "stream": true}),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), status, "{provider} {model}");
        let body: Value = response.json().await.unwrap();
        let error = &body["error"];
        assert_eq!(
            (
                error["type"].clone(),
                error["code"].clone(),
                error["message"].clone()
            ),
            (json!(kind), code, json!(message)),
            "{provider} {model}: {body}"
        );
        assert!(
            error.as_object().unwrap().contains_key("param"),
            "{provider} {model}"
        );
        assert!(body.get("detail").is_none() && error.get("metadata").is_none());
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    for (provider, gw, _) in &gateways {
        assert!(gw.usage.events().await.is_empty(), "{provider}");
    }
}

#[tokio::test]
async fn an_openrouter_error_after_the_200_fails_the_answer_and_is_not_metered() {
    let (gw, _) = named("openrouter", OpenRouter).await;
    let sse = gw
        .post(
            "/openai/v1/responses",
            &json!({"model": "m-midstream-error", "input": "hi", "stream": true}),
        )
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(sse.contains("event: response.failed"), "{sse}");
    assert!(!sse.contains("event: response.completed"), "{sse}");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(gw.usage.events().await.is_empty());
}
