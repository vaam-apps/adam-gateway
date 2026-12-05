//! A provider that speaks Chat Completions behind the Responses front door (ADR-0058, amended 2026-12-02): a
//! stub upstream with the chunk shapes read from the providers' docs on 2026-12-02. The gateway must give the
//! same compact stream and the same usage facts as the Responses adapter, a Responses SSE stream and object a
//! Responses client can read, and fail with clear classes.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "common.rs"]
mod common;

use std::time::Duration;

use adam_gateway::catalogue::ModelEntry;
use adam_gateway::chat::{ChatFlavour, MaxTokensParam, ReasoningParam};
use adam_llm_stream::{Decoder, ErrorClass, Item};
use common::{Harness, Options, entry, start};
use serde_json::{Value, json};

fn models() -> Vec<ModelEntry> {
    vec![
        entry("m-stream", "stream-model", &["text"]),
        entry("m-json", "json-model", &["text"]),
        entry("m-think", "think-model", &["text"]),
        entry("m-tools", "tools-model", &["text"]),
        entry("m-cut", "cut-model", &["text"]),
        entry("m-error", "error-model", &["text"]),
        entry("m-or", "or-model", &["text"]),
        entry("m-fail", "fail-model", &["text"]),
        entry("m-mistral", "mistral-model", &["text"]),
    ]
}

async fn chat(flavour: ChatFlavour) -> Harness {
    start(Options {
        chat: Some(flavour),
        models: Some(models()),
        ..Options::default()
    })
    .await
}

async fn compact(harness: &Harness, model: &str) -> Vec<Item> {
    harness.stub.gate.notify_one();
    let response = harness
        .post(
            "/openai/v1/responses",
            &json!({"model": model, "input": "hi"}),
        )
        .header("accept", "application/cbor-seq")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let mut decoder = Decoder::new();
    decoder.push(&response.bytes().await.unwrap()).unwrap()
}

fn without_header(items: Vec<Item>) -> Vec<Item> {
    items
        .into_iter()
        .filter(|i| !matches!(i, Item::Header { .. }))
        .collect()
}

#[tokio::test]
async fn the_compact_stream_and_the_usage_facts_equal_those_of_the_responses_adapter() {
    let responses = start(Options {
        models: Some(models()),
        ..Options::default()
    })
    .await;
    let chat = chat(ChatFlavour::default()).await;
    let (a, b) = (
        compact(&responses, "m-stream").await,
        compact(&chat, "m-stream").await,
    );
    assert!(matches!(b[0], Item::Header { .. }));
    assert_eq!(without_header(a), without_header(b.clone()));
    assert!(
        b.iter()
            .any(|i| matches!(i, Item::Text(t) if t == "the answer"))
    );

    let (ua, ub) = (
        responses.usage.wait_for(1).await,
        chat.usage.wait_for(1).await,
    );
    let facts = |e: &adam_gateway::usage::UsageEvent| {
        let mut v = serde_json::to_value(e).unwrap();
        for k in [
            "event_id",
            "occurred_at",
            "duration_ms",
            "first_token_ms",
            "trace",
        ] {
            v.as_object_mut().unwrap().remove(k);
        }
        v
    };
    assert_eq!(facts(&ua[0]), facts(&ub[0]));
    assert_eq!(
        (
            ub[0].prompt_tokens,
            ub[0].cached_tokens,
            ub[0].reasoning_tokens
        ),
        (1000, 400, Some(120))
    );
}

#[tokio::test]
async fn the_responses_sse_stream_and_the_whole_object_are_what_a_responses_client_reads() {
    let chat = chat(ChatFlavour::default()).await;
    chat.stub.gate.notify_one();
    let response = chat
        .post(
            "/openai/v1/responses",
            &json!({"model": "m-think", "input": "hi", "stream": true}),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(response.headers()["content-type"], "text/event-stream");
    let body = response.text().await.unwrap();
    let names: Vec<&str> = body
        .lines()
        .filter_map(|l| l.strip_prefix("event: "))
        .collect();
    assert_eq!(names.first(), Some(&"response.created"));
    assert_eq!(names.last(), Some(&"response.completed"));
    for expected in [
        "response.reasoning_summary_text.delta",
        "response.output_text.delta",
        "response.output_item.done",
    ] {
        assert!(names.contains(&expected), "{expected} in {names:?}");
    }
    // Every `data:` line is JSON whose `type` is the event name, with a rising sequence number.
    let mut last = -1_i64;
    for block in body.split("\n\n").filter(|b| !b.is_empty()) {
        let name = block
            .lines()
            .next()
            .unwrap()
            .strip_prefix("event: ")
            .unwrap();
        let data: Value = serde_json::from_str(
            block
                .lines()
                .nth(1)
                .unwrap()
                .strip_prefix("data: ")
                .unwrap(),
        )
        .unwrap();
        assert_eq!(data["type"], name);
        let seq = data["sequence_number"].as_i64().unwrap();
        assert!(seq > last);
        last = seq;
    }

    // No `stream`: the whole Responses object, collected from the chunks.
    let whole: Value = chat
        .post(
            "/openai/v1/responses",
            &json!({"model": "m-json", "input": "hi"}),
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(whole["object"], "response");
    assert_eq!(whole["status"], "completed");
    assert_eq!(whole["output"][0]["content"][0]["text"], "the answer");
    assert_eq!(whole["usage"]["input_tokens"], 1000);
    assert_eq!(whole["usage"]["input_tokens_details"]["cached_tokens"], 400);
    assert_eq!(chat.usage.wait_for(2).await.len(), 2);
}

#[tokio::test]
async fn reasoning_and_a_tool_call_in_pieces_reach_the_compact_stream() {
    let chat = chat(ChatFlavour::default()).await;
    let think = compact(&chat, "m-think").await;
    assert!(
        think
            .iter()
            .any(|i| matches!(i, Item::Reasoning(t) if t == "let me think"))
    );
    let tools = compact(&chat, "m-tools").await;
    assert!(
        tools
            .iter()
            .any(|i| matches!(i, Item::ToolCall { call_id, name, arguments }
        if call_id == "call_1" && name == "get_weather" && arguments == "{\"city\":\"Paris\"}"))
    );
    assert!(matches!(
        tools.last(),
        Some(Item::Trailer {
            stop: adam_llm_stream::Stop::ToolCalls,
            ..
        })
    ));
}

#[tokio::test]
async fn the_request_is_translated_and_the_flavour_decides_the_names() {
    let rich = json!({"model": "m-json", "instructions": "be brief", "max_output_tokens": 50, "temperature": 0.2,
        "reasoning": {"effort": "high"},
        "input": [{"role": "user", "content": [{"type": "input_text", "text": "hi"}]}],
        "tools": [{"type": "function", "name": "f", "parameters": {"type": "object"}}]});
    for (flavour, key, effort_key, limit_key, usage_option) in [
        (
            ChatFlavour::default(),
            "default",
            "reasoning_effort",
            "max_tokens",
            true,
        ),
        (
            ChatFlavour {
                reasoning: ReasoningParam::ReasoningObject,
                max_tokens: MaxTokensParam::MaxCompletionTokens,
                include_usage: false,
            },
            "openrouter",
            "reasoning",
            "max_completion_tokens",
            false,
        ),
    ] {
        let chat = chat(flavour).await;
        let response = chat
            .post("/openai/v1/responses", &rich)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200, "{key}");
        let seen = chat.stub.seen.lock().await.clone();
        assert_eq!(seen[0].path, "/chat/completions");
        let body = &seen[0].body;
        assert_eq!(body["model"], "json-model");
        assert_eq!(body["stream"], true, "always streamed upstream");
        assert_eq!(
            body["messages"][0],
            json!({"role": "system", "content": "be brief"})
        );
        assert_eq!(
            body["messages"][1],
            json!({"role": "user", "content": "hi"})
        );
        assert_eq!(body["tools"][0]["function"]["name"], "f");
        assert!(body.get(effort_key).is_some(), "{key}: {effort_key}");
        assert_eq!(body[limit_key], 50, "{key}");
        assert_eq!(body.get("stream_options").is_some(), usage_option, "{key}");
        assert!(body.get("input").is_none() && body.get("instructions").is_none());
        // The provider key is the bearer, and no identity goes upstream.
        assert!(seen[0].headers["authorization"].starts_with("Bearer "));
        assert!(!seen[0].headers.contains_key("x-account-id"));
    }
}

#[tokio::test]
async fn what_chat_completions_cannot_carry_is_a_400_that_names_it_and_sends_nothing() {
    let chat = chat(ChatFlavour::default()).await;
    for body in [
        json!({"model": "m-json", "input": "hi", "previous_response_id": "resp_1"}),
        json!({"model": "m-json", "input": "hi", "tools": [{"type": "web_search"}]}),
    ] {
        let response = chat
            .post("/openai/v1/responses", &body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 400, "{body}");
        let error: Value = response.json().await.unwrap();
        assert_eq!(error["error"]["code"], "unsupported_for_model");
    }
    assert!(chat.stub.seen.lock().await.is_empty());
}

#[tokio::test]
async fn a_provider_error_is_passed_on_and_not_metered() {
    let chat = chat(ChatFlavour::default()).await;
    let response = chat
        .post(
            "/openai/v1/responses",
            &json!({"model": "m-fail", "input": "hi", "stream": true}),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 429);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["error"]["type"], "rate_limit");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(chat.usage.events().await.is_empty());
}

#[tokio::test]
async fn a_cut_stream_and_an_error_chunk_end_the_compact_stream_with_an_error_and_are_not_metered()
{
    let chat = chat(ChatFlavour::default()).await;
    let cut = compact(&chat, "m-cut").await;
    assert!(matches!(
        cut.last(),
        Some(Item::Error {
            class: ErrorClass::Closed,
            ..
        })
    ));
    let error = compact(&chat, "m-error").await;
    assert!(matches!(
        error.last(),
        Some(Item::Error {
            class: ErrorClass::Provider,
            ..
        })
    ));
    assert!(
        !cut.iter()
            .chain(&error)
            .any(|i| matches!(i, Item::Trailer { .. }))
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(chat.usage.events().await.is_empty());
}

#[tokio::test]
async fn an_openrouter_shaped_stream_with_a_keep_alive_and_usage_on_an_empty_choice_is_read() {
    let chat = chat(ChatFlavour::default()).await;
    let items = compact(&chat, "m-or").await;
    assert!(
        items
            .iter()
            .any(|i| matches!(i, Item::Text(t) if t == "the answer"))
    );
    assert!(matches!(
        items.last(),
        Some(Item::Trailer {
            input_tokens: 1000,
            ..
        })
    ));
    assert_eq!(chat.usage.wait_for(1).await[0].prompt_tokens, 1000);
}

#[tokio::test]
async fn a_mistral_shaped_stream_with_typed_content_chunks_and_usage_on_the_finish_chunk_is_read() {
    // Mistral lists no `stream_options` (docs read 2026-12-02), so its flavour sends none.
    let chat = chat(ChatFlavour {
        include_usage: false,
        ..ChatFlavour::default()
    })
    .await;
    let items = compact(&chat, "m-mistral").await;
    assert!(
        items
            .iter()
            .any(|i| matches!(i, Item::Reasoning(t) if t == "let me think"))
    );
    let text: String = items
        .iter()
        .filter_map(|i| match i {
            Item::Text(t) => Some(t.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(text, "the answer");
    assert!(matches!(
        items.last(),
        Some(Item::Trailer {
            input_tokens: 1000,
            cached_input_tokens: Some(400),
            ..
        })
    ));
    assert!(
        chat.stub.seen.lock().await[0]
            .body
            .get("stream_options")
            .is_none()
    );
    assert_eq!(chat.usage.wait_for(1).await[0].prompt_tokens, 1000);
}
