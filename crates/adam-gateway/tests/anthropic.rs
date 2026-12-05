//! An Anthropic Messages provider behind the Responses front door (ADR-0058, amended 2026-12-02): a stub with the
//! event shapes read from Anthropic's docs on 2026-12-02. The compact stream and the usage facts must follow the
//! same rules as for any provider; the three input counts are summed; an error body is reshaped.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "common.rs"]
mod common;

use std::time::Duration;

use adam_gateway::anthropic::{AnthropicSettings, Auth, Thinking};
use adam_gateway::catalogue::ModelEntry;
use adam_llm_stream::{Decoder, ErrorClass, Item, Stop};
use common::{Harness, Options, entry, start};
use serde_json::{Value, json};

fn models() -> Vec<ModelEntry> {
    ["stream", "json", "think", "tools", "cut", "error", "fail"]
        .iter()
        .map(|n| entry(&format!("m-{n}"), &format!("{n}-model"), &["text"]))
        .collect()
}

async fn anthropic(settings: AnthropicSettings) -> Harness {
    start(Options {
        anthropic: Some(settings),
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
async fn the_compact_stream_and_the_usage_facts_sum_the_three_input_counts() {
    let gw = anthropic(AnthropicSettings::default()).await;
    let items = compact(&gw, "m-stream").await;
    assert!(
        items
            .iter()
            .any(|i| matches!(i, Item::Text(t) if t == "the answer"))
    );
    assert!(matches!(
        items.last(),
        Some(Item::Trailer {
            stop: Stop::Stop,
            input_tokens: 1000,
            output_tokens: 500,
            cached_input_tokens: Some(400),
            reasoning_output_tokens: None
        })
    ));
    let usage = gw.usage.wait_for(1).await;
    assert_eq!(
        (
            usage[0].prompt_tokens,
            usage[0].cached_tokens,
            usage[0].cache_write_tokens,
            usage[0].completion_tokens,
            usage[0].reasoning_tokens
        ),
        (1000, 400, 100, 500, None),
        "input_tokens 500 + cache write 100 + cache read 400; thinking tokens are not reported apart"
    );
}

#[tokio::test]
async fn thinking_text_and_a_tool_call_reach_the_compact_stream() {
    let gw = anthropic(AnthropicSettings::default()).await;
    let think = compact(&gw, "m-think").await;
    assert!(
        think
            .iter()
            .any(|i| matches!(i, Item::Reasoning(t) if t == "let me think"))
    );
    assert!(
        think
            .iter()
            .any(|i| matches!(i, Item::Text(t) if t == "the answer"))
    );
    let tools = compact(&gw, "m-tools").await;
    assert!(
        tools
            .iter()
            .any(|i| matches!(i, Item::ToolCall { call_id, name, arguments }
        if call_id == "toolu_1" && name == "get_weather" && arguments == "{\"city\":\"Paris\"}"))
    );
    assert!(matches!(
        tools.last(),
        Some(Item::Trailer {
            stop: Stop::ToolCalls,
            ..
        })
    ));
}

#[tokio::test]
async fn the_responses_sse_and_the_whole_object_are_rendered_from_the_events() {
    let gw = anthropic(AnthropicSettings::default()).await;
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
    assert!(body.contains("event: response.reasoning_summary_text.delta"));
    assert!(body.trim_end().ends_with('}') && body.contains("event: response.completed"));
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
    assert_eq!(whole["usage"]["input_tokens"], 1000);
    assert_eq!(
        whole["usage"]["input_tokens_details"]["cache_write_tokens"],
        100
    );
    let usage = gw.usage.wait_for(1).await;
    assert_eq!(usage[0].cache_write_tokens, 100);
}

#[tokio::test]
async fn the_request_carries_the_version_the_key_and_a_required_max_tokens() {
    let rich = json!({"model": "m-json", "instructions": "be brief", "reasoning": {"effort": "high"}, "input": "hi"});
    for (settings, header, value_prefix) in [
        (AnthropicSettings::default(), "x-api-key", ""),
        (
            AnthropicSettings {
                auth: Auth::Bearer,
                version: "2026-10-21".to_owned(),
                default_max_tokens: 123,
                thinking: Thinking::Adaptive,
            },
            "authorization",
            "Bearer ",
        ),
    ] {
        let gw = anthropic(settings.clone()).await;
        assert_eq!(
            gw.post("/openai/v1/responses", &rich)
                .send()
                .await
                .unwrap()
                .status(),
            200
        );
        let seen = gw.stub.seen.lock().await.clone();
        assert_eq!(seen[0].path, "/messages");
        assert!(seen[0].headers[header].starts_with(value_prefix));
        assert!(seen[0].headers[header].ends_with(common::PROVIDER_KEY));
        assert_eq!(seen[0].headers["anthropic-version"], settings.version);
        assert_eq!(seen[0].body["max_tokens"], settings.default_max_tokens);
        assert_eq!(seen[0].body["system"], "be brief");
        assert_eq!(seen[0].body["output_config"]["effort"], "high");
        assert_eq!(
            seen[0].body.get("thinking").is_some(),
            settings.thinking == Thinking::Adaptive
        );
        assert_eq!(seen[0].body["stream"], true);
        assert!(!seen[0].headers.contains_key("x-account-id"));
    }
}

#[tokio::test]
async fn an_anthropic_error_is_reshaped_as_openai_keeps_its_status_and_is_not_metered() {
    let gw = anthropic(AnthropicSettings::default()).await;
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
    assert_eq!(body["error"]["type"], "rate_limit_error");
    assert_eq!(body["error"]["message"], "slow down");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(gw.usage.events().await.is_empty());
}

#[tokio::test]
async fn a_cut_stream_and_an_in_stream_error_end_with_an_error_item_and_are_not_metered() {
    let gw = anthropic(AnthropicSettings::default()).await;
    let cut = compact(&gw, "m-cut").await;
    assert!(matches!(
        cut.last(),
        Some(Item::Error {
            class: ErrorClass::Closed,
            ..
        })
    ));
    let error = compact(&gw, "m-error").await;
    assert!(matches!(
        error.last(),
        Some(Item::Error {
            class: ErrorClass::Provider,
            ..
        })
    ));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(gw.usage.events().await.is_empty());
}

#[tokio::test]
async fn a_caller_who_leaves_is_metered_for_the_counts_the_provider_gave_so_far() {
    let gw = anthropic(AnthropicSettings::default()).await;
    // The stub holds the rest of the answer behind the gate, which is never opened.
    let mut response = gw
        .post(
            "/openai/v1/responses",
            &json!({"model": "m-stream", "input": "hi", "stream": true}),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert!(response.chunk().await.unwrap().is_some());
    drop(response);
    let usage = gw.usage.wait_for(1).await;
    assert_eq!(
        (
            usage[0].prompt_tokens,
            usage[0].cached_tokens,
            usage[0].completion_tokens
        ),
        (1000, 400, 1),
        "`message_start`'s three input counts and its one output token"
    );
}

#[tokio::test]
async fn what_messages_cannot_carry_is_a_400_and_sends_nothing() {
    let gw = anthropic(AnthropicSettings::default()).await;
    let response = gw
        .post(
            "/openai/v1/responses",
            &json!({"model": "m-json", "input": "hi", "tools": [{"type": "web_search"}]}),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 400);
    assert!(gw.stub.seen.lock().await.is_empty());
}
