//! A Gemini provider behind the Responses front door (ADR-0058, amended 2026-12-02): a stub with the chunk shapes
//! read from Google's docs on 2026-12-02. The usage facts follow the same rules as for any provider, thinking and
//! cached counts are read, and a tool call's thought signature survives a stateless round trip in the `call_id`.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "common.rs"]
mod common;

use std::time::Duration;

use adam_gateway::catalogue::ModelEntry;
use adam_gateway::gemini::{GeminiSettings, GeminiThinking};
use adam_llm_stream::{Decoder, ErrorClass, Item, Stop};
use common::{Harness, Options, entry, start};
use serde_json::{Value, json};

fn models() -> Vec<ModelEntry> {
    ["stream", "json", "think", "tools", "cut", "fail"]
        .iter()
        .map(|n| entry(&format!("m-{n}"), &format!("{n}-model"), &["text"]))
        .collect()
}

async fn gemini(settings: GeminiSettings) -> Harness {
    start(Options {
        gemini: Some(settings),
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
    Decoder::new()
        .push(&response.bytes().await.unwrap())
        .unwrap()
}

#[tokio::test]
async fn usage_reads_the_cached_count_and_the_thinking_count_and_sums_candidates_with_thinking() {
    let gw = gemini(GeminiSettings::default()).await;
    let items = compact(&gw, "m-stream").await;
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
            stop: Stop::Stop,
            input_tokens: 1000,
            output_tokens: 500,
            cached_input_tokens: Some(400),
            reasoning_output_tokens: Some(120)
        })
    ));
    let usage = gw.usage.wait_for(1).await;
    assert_eq!(
        (
            usage[0].prompt_tokens,
            usage[0].cached_tokens,
            usage[0].completion_tokens,
            usage[0].reasoning_tokens
        ),
        (1000, 400, 500, Some(120))
    );
    // Gemini reports no cache-write count (explicit caches are billed by storage time): none is invented.
    assert_eq!(usage[0].cache_write_tokens, 0);
}

#[tokio::test]
async fn thoughts_are_reasoning_and_a_signed_tool_call_carries_its_signature_in_the_call_id() {
    let gw = gemini(GeminiSettings::default()).await;
    let think = compact(&gw, "m-think").await;
    assert!(
        think
            .iter()
            .any(|i| matches!(i, Item::Reasoning(t) if t == "let me think"))
    );
    let tools = compact(&gw, "m-tools").await;
    let Some(Item::ToolCall {
        call_id,
        name,
        arguments,
    }) = tools.iter().find(|i| matches!(i, Item::ToolCall { .. }))
    else {
        panic!("{tools:?}")
    };
    assert_eq!(
        (name.as_str(), arguments.as_str()),
        ("get_weather", "{\"city\":\"Paris\"}")
    );
    assert!(call_id.ends_with("~SIGABC"), "{call_id}");
    assert!(matches!(
        tools.last(),
        Some(Item::Trailer {
            stop: Stop::ToolCalls,
            ..
        })
    ));

    // The client replays its history with that `call_id`: the gateway keeps no state, and the signature
    // goes back to Gemini on the `functionCall` part.
    let replay = json!({"model": "m-json", "input": [
        {"role": "user", "content": "weather?"},
        {"type": "function_call", "call_id": call_id, "name": "get_weather", "arguments": "{\"city\":\"Paris\"}"},
        {"type": "function_call_output", "call_id": call_id, "output": "sunny"}]});
    assert_eq!(
        gw.post("/openai/v1/responses", &replay)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    let seen = gw.stub.seen.lock().await.clone();
    let body = &seen.last().unwrap().body;
    assert_eq!(body["contents"][1]["role"], "model");
    assert_eq!(
        body["contents"][1]["parts"][0]["thoughtSignature"],
        "SIGABC"
    );
    assert_eq!(
        body["contents"][2]["parts"][0]["functionResponse"]["name"],
        "get_weather"
    );
    assert_eq!(
        body["contents"][2]["parts"][0]["functionResponse"]["response"],
        json!({"result": "sunny"})
    );
}

#[tokio::test]
async fn the_request_goes_to_the_stream_path_with_the_key_header_and_the_thinking_config() {
    let rich = json!({"model": "m-json", "instructions": "be brief", "max_output_tokens": 77, "reasoning": {"effort": "high"}, "input": "hi"});
    for (settings, level) in [
        (GeminiSettings::default(), false),
        (
            GeminiSettings {
                thinking: GeminiThinking::Level,
            },
            true,
        ),
    ] {
        let gw = gemini(settings).await;
        assert_eq!(
            gw.post("/openai/v1/responses", &rich)
                .send()
                .await
                .unwrap()
                .status(),
            200
        );
        let seen = gw.stub.seen.lock().await.clone();
        assert_eq!(
            seen[0].path,
            "/models/json-model:streamGenerateContent?alt=sse"
        );
        assert_eq!(seen[0].headers["x-goog-api-key"], common::PROVIDER_KEY);
        assert!(!seen[0].headers.contains_key("authorization"));
        let body = &seen[0].body;
        assert_eq!(body["systemInstruction"]["parts"][0]["text"], "be brief");
        assert_eq!(body["generationConfig"]["maxOutputTokens"], 77);
        assert_eq!(
            body["generationConfig"]["thinkingConfig"]["includeThoughts"],
            true
        );
        assert_eq!(
            body["generationConfig"]["thinkingConfig"]
                .get("thinkingLevel")
                .is_some(),
            level
        );
        assert!(body.get("model").is_none(), "the model is in the path");
        assert!(!seen[0].headers.contains_key("x-account-id"));
    }
}

#[tokio::test]
async fn the_whole_object_and_the_responses_sse_are_rendered_from_the_events() {
    let gw = gemini(GeminiSettings::default()).await;
    let whole: Value = gw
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
    assert_eq!(whole["output"][0]["content"][0]["text"], "the answer");
    assert_eq!(
        whole["usage"]["output_tokens_details"]["reasoning_tokens"],
        120
    );
    gw.stub.gate.notify_one();
    let body = gw
        .post(
            "/openai/v1/responses",
            &json!({"model": "m-think", "input": "hi", "stream": true}),
        )
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        body.contains("event: response.reasoning_summary_text.delta")
            && body.contains("event: response.completed")
    );
}

#[tokio::test]
async fn an_error_is_reshaped_a_cut_stream_is_an_error_item_and_neither_is_metered() {
    let gw = gemini(GeminiSettings::default()).await;
    let response = gw
        .post(
            "/openai/v1/responses",
            &json!({"model": "m-fail", "input": "hi", "stream": true}),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 429);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["error"]["code"], "RESOURCE_EXHAUSTED");
    let cut = compact(&gw, "m-cut").await;
    assert!(matches!(
        cut.last(),
        Some(Item::Error {
            class: ErrorClass::Closed,
            ..
        })
    ));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(gw.usage.events().await.is_empty());
}

#[tokio::test]
async fn what_gemini_cannot_carry_here_is_a_400_and_sends_nothing() {
    let gw = gemini(GeminiSettings::default()).await;
    for body in [
        json!({"model": "m-json", "input": "hi", "tools": [{"type": "web_search"}]}),
        json!({"model": "m-json", "input": [{"type": "function_call_output", "call_id": "nope", "output": "x"}]}),
    ] {
        let response = gw.post("/openai/v1/responses", &body).send().await.unwrap();
        assert_eq!(response.status(), 400, "{body}");
    }
    assert!(gw.stub.seen.lock().await.is_empty());
}
