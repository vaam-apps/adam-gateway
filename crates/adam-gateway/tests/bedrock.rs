//! Anthropic's models on Amazon Bedrock behind the Responses front door (`upstreamWire: anthropic_bedrock`): a local stub
//! that answers `InvokeModelWithResponseStream` with AWS event-stream frames, cut across network reads at odd places.
//! It checks what goes up (the path with the model id in it, the bearer key, `anthropic_version`, no `model`, no
//! `stream`) and that what comes back reads as it does from Anthropic's own API. No call leaves the machine.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "common.rs"]
mod common;

use std::sync::Arc;
use std::time::Duration;

use adam_gateway::catalogue::ModelEntry;
use adam_gateway::eventstream::encode;
use adam_gateway::provider_bedrock::{AnthropicBedrock, BedrockSettings};
use adam_gateway::wire::Wire;
use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use common::{Harness, Options, entry, start};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::Mutex;

const KEY: &str = "bedrock-api-key-for-the-stub";
/// An inference profile ARN: its `/` must stay inside the path segment.
const ARN: &str =
    "arn:aws:bedrock:us-east-1:123456789012:inference-profile/global.anthropic.stream-model";

/// One request the stub received: its raw path, its headers and its JSON body.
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

/// One `chunk` event carrying `event`, framed as Bedrock frames it.
fn chunk(event: &Value) -> Vec<u8> {
    let payload = json!({"bytes": STANDARD.encode(event.to_string())});
    encode(
        &[
            (":event-type", "chunk"),
            (":content-type", "application/json"),
            (":message-type", "event"),
        ],
        payload.to_string().as_bytes(),
    )
}

/// A whole answer: text, usage with cache reads and writes, and Bedrock's extra metrics on `message_stop`.
fn answer() -> Vec<u8> {
    [
        json!({"type": "message_start", "message": {"id": "msg_bdrk_1", "type": "message", "role": "assistant", "model": "claude-x", "content": [], "usage": {"input_tokens": 500, "cache_creation_input_tokens": 100, "cache_read_input_tokens": 400, "output_tokens": 1}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "ping"}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "the "}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "answer"}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 500}}),
        json!({"type": "message_stop", "amazon-bedrock-invocationMetrics": {"inputTokenCount": 500, "outputTokenCount": 500}}),
    ]
    .iter()
    .flat_map(chunk)
    .collect()
}

/// `bytes` as a body that arrives in reads of 7 bytes: every frame is split, most inside their prelude.
fn in_pieces(bytes: Vec<u8>) -> Body {
    let pieces: Vec<Result<Bytes, std::io::Error>> = bytes
        .chunks(7)
        .map(|c| Ok(Bytes::copy_from_slice(c)))
        .collect();
    Body::from_stream(futures_util::stream::iter(pieces))
}

fn framed(bytes: Vec<u8>) -> Response {
    (
        [("content-type", "application/vnd.amazon.eventstream")],
        in_pieces(bytes),
    )
        .into_response()
}

async fn handle(stub: Arc<Stub>, uri: Uri, headers: HeaderMap, body: Bytes) -> Response {
    let path = uri.path().to_owned();
    stub.seen.lock().await.push(Seen {
        path: path.clone(),
        headers,
        body: serde_json::from_slice(&body).unwrap_or(Value::Null),
    });
    let Some(model) = path
        .strip_prefix("/model/")
        .and_then(|p| p.strip_suffix("/invoke-with-response-stream"))
    else {
        return StatusCode::NOT_FOUND.into_response();
    };
    match model {
        "global.anthropic.refused-model" => (
            StatusCode::BAD_REQUEST,
            [(
                "x-amzn-errortype",
                "ValidationException:http://internal.amazon.com/coral/com.amazon.bedrock/",
            )],
            r#"{"message":"The provided model identifier is invalid."}"#,
        )
            .into_response(),
        "global.anthropic.throttled-model" => {
            let mut bytes = chunk(
                &json!({"type": "message_start", "message": {"id": "msg_2", "usage": {"input_tokens": 10, "output_tokens": 1}}}),
            );
            bytes.extend(encode(
                &[
                    (":exception-type", "throttlingException"),
                    (":content-type", "application/json"),
                    (":message-type", "exception"),
                ],
                br#"{"message":"Too many requests, please wait before trying again."}"#,
            ));
            framed(bytes)
        }
        "global.anthropic.cut-model" => {
            let mut bytes = answer();
            bytes.truncate(bytes.len() - 30);
            framed(bytes)
        }
        "global.anthropic.corrupt-model" => {
            let mut bytes = answer();
            let middle = bytes.len() / 2;
            bytes[middle] ^= 0x55;
            framed(bytes)
        }
        _ => framed(answer()),
    }
}

async fn start_bedrock_stub() -> (Arc<Stub>, String) {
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
    let mut models: Vec<ModelEntry> = ["refused", "throttled", "cut", "corrupt"]
        .iter()
        .map(|n| {
            entry(
                &format!("m-{n}"),
                &format!("global.anthropic.{n}-model"),
                &["text", "image"],
            )
        })
        .collect();
    models.push(entry("m-stream", ARN, &["text", "image"]));
    models
}

async fn bedrock(settings: BedrockSettings) -> (Harness, Arc<Stub>) {
    let (stub, base) = start_bedrock_stub().await;
    let provider = AnthropicBedrock::new(
        "stub".to_owned(),
        &base,
        vec![Wire::Responses],
        Some(KEY.to_owned()),
        "aws.bedrock".to_owned(),
        Duration::from_secs(10),
        settings,
    )
    .unwrap();
    let harness = start(Options {
        provider: Some(Arc::new(provider)),
        models: Some(models()),
        ..Options::default()
    })
    .await;
    (harness, stub)
}

#[tokio::test]
async fn the_call_goes_to_the_model_s_path_with_the_bearer_key_and_the_bedrock_body() {
    let (gw, stub) = bedrock(BedrockSettings::default()).await;
    let response = gw
        .post(
            "/openai/v1/responses",
            &json!({"model": "m-stream", "instructions": "be brief", "input": "hi", "max_output_tokens": 77}),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let seen = stub.seen.lock().await.clone();
    assert_eq!(seen.len(), 1);
    assert_eq!(
        seen[0].path,
        "/model/arn:aws:bedrock:us-east-1:123456789012:inference-profile%2Fglobal.anthropic.stream-model/invoke-with-response-stream"
    );
    assert_eq!(seen[0].headers["authorization"], format!("Bearer {KEY}"));
    assert_eq!(seen[0].headers["content-type"], "application/json");
    assert_eq!(
        seen[0].headers["accept"],
        "application/vnd.amazon.eventstream"
    );
    assert!(!seen[0].headers.contains_key("x-api-key"));
    assert!(!seen[0].headers.contains_key("anthropic-version"));
    assert!(!seen[0].headers.contains_key("x-account-id"));
    let body = &seen[0].body;
    assert_eq!(body["anthropic_version"], "bedrock-2023-05-31");
    assert!(body.get("model").is_none(), "{body}");
    assert!(body.get("stream").is_none(), "{body}");
    assert_eq!(body["max_tokens"], 77);
    assert_eq!(body["system"], "be brief");
    assert_eq!(body["messages"][0]["content"][0]["text"], "hi");

    // `anthropicVersion` replaces the default.
    let (gw, stub) = bedrock(BedrockSettings {
        anthropic_version: "2026-10-21".to_owned(),
        ..BedrockSettings::default()
    })
    .await;
    gw.post(
        "/openai/v1/responses",
        &json!({"model": "m-stream", "input": "hi"}),
    )
    .send()
    .await
    .unwrap();
    assert_eq!(
        stub.seen.lock().await[0].body["anthropic_version"],
        "2026-10-21"
    );
}

#[tokio::test]
async fn the_framed_answer_reads_as_anthropic_s_with_the_three_input_counts_summed() {
    let (gw, _) = bedrock(BedrockSettings::default()).await;
    let whole: Value = gw
        .post(
            "/openai/v1/responses",
            &json!({"model": "m-stream", "input": "hi"}),
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(whole["status"], "completed", "{whole}");
    assert_eq!(whole["output"][0]["content"][0]["text"], "the answer");
    assert_eq!(whole["usage"]["input_tokens"], 1000);
    assert_eq!(whole["usage"]["output_tokens"], 500);
    assert_eq!(
        whole["usage"]["input_tokens_details"]["cache_write_tokens"],
        100
    );
    let usage = gw.usage.wait_for(1).await;
    assert_eq!(
        (
            usage[0].prompt_tokens,
            usage[0].cached_tokens,
            usage[0].cache_write_tokens,
            usage[0].completion_tokens
        ),
        (1000, 400, 100, 500)
    );

    let sse = gw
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
    assert!(sse.contains("event: response.output_text.delta"), "{sse}");
    assert!(sse.contains("event: response.completed"), "{sse}");
}

#[tokio::test]
async fn an_aws_error_keeps_its_status_and_is_reshaped_as_openai_s() {
    let (gw, _) = bedrock(BedrockSettings::default()).await;
    let response = gw
        .post(
            "/openai/v1/responses",
            &json!({"model": "m-refused", "input": "hi", "stream": true}),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 400);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["error"]["code"], "ValidationException");
    assert_eq!(
        body["error"]["message"],
        "The provided model identifier is invalid."
    );
}

#[tokio::test]
async fn an_exception_in_the_stream_fails_the_response() {
    let (gw, _) = bedrock(BedrockSettings::default()).await;
    let sse = gw
        .post(
            "/openai/v1/responses",
            &json!({"model": "m-throttled", "input": "hi", "stream": true}),
        )
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(sse.contains("event: response.failed"), "{sse}");
    assert!(!sse.contains("event: response.completed"), "{sse}");
}

#[tokio::test]
async fn a_cut_or_corrupt_stream_never_completes() {
    for model in ["m-cut", "m-corrupt"] {
        let (gw, _) = bedrock(BedrockSettings::default()).await;
        let sse = gw
            .post(
                "/openai/v1/responses",
                &json!({"model": model, "input": "hi", "stream": true}),
            )
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap_or_default();
        assert!(!sse.contains("event: response.completed"), "{model}: {sse}");
    }
}

#[tokio::test]
async fn an_image_by_url_and_a_hosted_tool_are_a_400_and_send_nothing() {
    let (gw, stub) = bedrock(BedrockSettings::default()).await;
    for request in [
        json!({"model": "m-stream", "input": [{"role": "user", "content": [{"type": "input_image", "image_url": "https://example.com/cat.png"}]}]}),
        json!({"model": "m-stream", "input": "hi", "tools": [{"type": "web_search"}]}),
    ] {
        let response = gw
            .post("/openai/v1/responses", &request)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 400);
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["error"]["code"], "unsupported_for_model", "{body}");
    }
    assert!(stub.seen.lock().await.is_empty());
}
