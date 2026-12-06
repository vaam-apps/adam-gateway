//! A chained second turn on DeepInfra (`previous_response_id`, emulated over Chat Completions). A fake DeepInfra answers the
//! first turn with reasoning and text, and refuses with a 400, as DeepSeek models do, a request that carries `tools` while an
//! earlier assistant message has no `reasoning_content` (production, 2026-12-06 05:12Z). The gateway must send the reasoning
//! back, and must log the provider's message.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "common.rs"]
mod common;

use std::sync::Arc;
use std::time::Duration;

use adam_gateway::provider::ModelProvider;
use adam_gateway::provider_chat::ChatUpstream;
use adam_gateway::provider_deepinfra::DeepInfra;
use adam_gateway::store::{DEFAULT_RETENTION, MemoryResponseStore};
use adam_gateway::wire::Wire;
use axum::body::{Body, Bytes};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use common::{Options, entry, start};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::Mutex;

const RESPONSES: &str = "/openai/v1/responses";

type Seen = Arc<Mutex<Vec<Value>>>;

async fn fake_deepinfra(seen: Seen, body: Bytes) -> Response {
    let body: Value = serde_json::from_slice(&body).unwrap();
    seen.lock().await.push(body.clone());
    let messages = body["messages"].as_array().unwrap();
    let has_tools = body.get("tools").is_some();
    let bare_assistant = messages
        .iter()
        .any(|m| m["role"] == "assistant" && m.get("reasoning_content").is_none());
    if has_tools && bare_assistant {
        return (
            StatusCode::BAD_REQUEST,
            [("content-type", "application/json")],
            r#"{"error":{"message":"The reasoning_content in the thinking mode must be passed back to the API.","type":"invalid_request_error"}}"#,
        )
            .into_response();
    }
    let data = |delta: Value, finish: Value| {
        format!(
            "data: {}\n\n",
            json!({"id": "c1", "object": "chat.completion.chunk", "model": "deepseek-ai/DeepSeek-V4.1-Flash",
                "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]})
        )
    };
    let stream = [
        data(json!({"role": "assistant", "content": ""}), Value::Null),
        data(json!({"reasoning_content": "the user greets me"}), Value::Null),
        data(json!({"content": "Hi!"}), json!("stop")),
        format!(
            "data: {}\n\n",
            json!({"id": "c1", "choices": [], "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}})
        ),
        "data: [DONE]\n\n".to_owned(),
    ]
    .concat();
    ([("content-type", "text/event-stream")], Body::from(stream)).into_response()
}

async fn gateway() -> (common::Harness, Seen) {
    let seen: Seen = Arc::default();
    let served = Arc::clone(&seen);
    let app =
        axum::Router::new().fallback(move |body: Bytes| fake_deepinfra(Arc::clone(&served), body));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let upstream = ChatUpstream::with_adapter(
        "stub".to_owned(),
        &base,
        vec![Wire::Responses],
        Some("k".to_owned()),
        "openai".to_owned(),
        Duration::from_secs(10),
        DeepInfra,
    )
    .unwrap();
    let provider: Arc<dyn ModelProvider> = Arc::new(upstream);
    let harness = start(Options {
        provider: Some(provider),
        models: Some(vec![entry(
            "m-deepseek",
            "deepseek-ai/DeepSeek-V4.1-Flash",
            &["text"],
        )]),
        responses: Some(Arc::new(MemoryResponseStore::new(DEFAULT_RETENTION))),
        ..Options::default()
    })
    .await;
    (harness, seen)
}

fn body(input: &str, previous: Option<&str>) -> Value {
    let mut body = json!({
        "model": "m-deepseek", "store": true, "instructions": "be brief", "reasoning": {"effort": "low"},
        "tools": [{"type": "function", "name": "ask_user", "description": "ask", "parameters": {"type": "object", "properties": {}}}],
        "input": [{"role": "user", "content": input}],
    });
    if let Some(id) = previous {
        body["previous_response_id"] = json!(id);
    }
    body
}

async fn create(harness: &common::Harness, body: &Value) -> Response<Body> {
    let response = harness
        .client
        .post(format!("{}{RESPONSES}", harness.base))
        .header("x-edge-verified", "1")
        .header("x-account-id", "acc_a")
        .header("x-edge-kind", "phone")
        .json(body)
        .send()
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.bytes().await.unwrap();
    Response::builder()
        .status(status)
        .body(Body::from(bytes))
        .unwrap()
}

async fn json_of(response: Response<Body>) -> (StatusCode, Value) {
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

#[tokio::test]
async fn a_chained_second_turn_sends_the_first_turn_s_reasoning_back_to_deepinfra() {
    let (harness, seen) = gateway().await;
    let (status, first) = json_of(create(&harness, &body("Hi", None)).await).await;
    assert_eq!(status, 200, "{first}");
    let id = first["id"].as_str().unwrap().to_owned();
    // The store is written from a task after the answer ends.
    for _ in 0..200 {
        let stored = harness
            .client
            .get(format!("{}{RESPONSES}/{id}", harness.base))
            .header("x-edge-verified", "1")
            .header("x-account-id", "acc_a")
            .header("x-edge-kind", "phone")
            .send()
            .await
            .unwrap();
        if stored.status() == 200 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let (status, second) = json_of(create(&harness, &body("Again", Some(&id))).await).await;
    assert_eq!(status, 200, "a chained second turn is refused: {second}");
    let seen = seen.lock().await;
    assert_eq!(
        seen.last().unwrap()["messages"],
        json!([
            {"role": "system", "content": "be brief"},
            {"role": "user", "content": "Hi"},
            {"role": "assistant", "content": "Hi!", "reasoning_content": "the user greets me"},
            {"role": "user", "content": "Again"},
        ])
    );
}

#[tokio::test]
async fn the_fake_refuses_a_history_with_no_reasoning_and_the_caller_hears_why() {
    // The shape of the bug: a history with an assistant turn and no reasoning, with tools.
    let (harness, _) = gateway().await;
    let history = json!({
        "model": "m-deepseek", "instructions": "x",
        "tools": [{"type": "function", "name": "t", "parameters": {"type": "object"}}],
        "input": [
            {"role": "user", "content": "a"},
            {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "b"}]},
            {"role": "user", "content": "c"},
        ],
    });
    let (status, answer) = json_of(create(&harness, &history).await).await;
    assert_eq!(status, 400);
    assert!(
        answer["error"]["message"]
            .as_str()
            .unwrap()
            .contains("reasoning_content")
    );
}
