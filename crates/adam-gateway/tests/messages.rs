//! The Anthropic Messages front door (`/anthropic/v1/messages`, ADR-0058, amended 2026-12-03) against the gateway's
//! stub providers: a whole answer, the streamed events in Anthropic's order, a tool-use round trip, the budget gate,
//! Anthropic's error shape, stop sequences and the model list. The usage records are the same as on `/v1/responses`.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "common.rs"]
mod common;

use std::sync::Arc;

use adam_gateway::anthropic::AnthropicSettings;
use adam_gateway::budget::{BudgetDecision, BudgetMode, BudgetSource, BudgetUnavailable};
use adam_gateway::catalogue::ModelEntry;
use adam_gateway::testkit::FixedBudget;
use common::{Harness, Options, entry, start};
use serde_json::{Value, json};

const MESSAGES: &str = "/anthropic/v1/messages";

fn call(model: &str) -> Value {
    json!({"model": model, "max_tokens": 256, "messages": [{"role": "user", "content": "hi"}]})
}

/// The events of an SSE body: each `event:` name, checked against its data's `type`, and the data.
fn events(body: &str) -> Vec<Value> {
    body.split("\n\n")
        .filter(|block| !block.trim().is_empty())
        .map(|block| {
            let name = block
                .lines()
                .find_map(|l| l.strip_prefix("event: "))
                .expect("an event name");
            let data: Value = serde_json::from_str(
                block
                    .lines()
                    .find_map(|l| l.strip_prefix("data: "))
                    .expect("data"),
            )
            .unwrap();
            assert_eq!(data["type"], name, "the event name is the data's type");
            data
        })
        .collect()
}

fn names(events: &[Value]) -> Vec<&str> {
    events.iter().map(|e| e["type"].as_str().unwrap()).collect()
}

async fn anthropic_upstream(models: &[&str]) -> Harness {
    start(Options {
        anthropic: Some(AnthropicSettings::default()),
        models: Some(
            models
                .iter()
                .map(|n| entry(&format!("m-{n}"), &format!("{n}-model"), &["text"]))
                .collect::<Vec<ModelEntry>>(),
        ),
        ..Options::default()
    })
    .await
}

#[tokio::test]
async fn a_whole_answer_is_one_message_with_anthropics_usage_and_the_same_usage_record() {
    let gw = start(Options::default()).await;
    let response = gw.post(MESSAGES, &call("m-json")).send().await.unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["content-type"], "application/json");
    let message: Value = response.json().await.unwrap();
    assert_eq!(message["type"], "message");
    assert_eq!(message["role"], "assistant");
    assert_eq!(message["model"], "m-json");
    assert!(message["id"].as_str().unwrap().starts_with("msg_"));
    assert_eq!(
        message["content"],
        json!([{"type": "text", "text": "the answer"}])
    );
    assert_eq!(message["stop_reason"], "end_turn");
    assert_eq!(message["stop_sequence"], Value::Null);
    // The stub counts 1000 in (400 from the cache), 500 out (120 reasoning): Anthropic's input leaves the cache out.
    assert_eq!(
        message["usage"],
        json!({"input_tokens": 600, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 400,
            "output_tokens": 500, "output_tokens_details": {"thinking_tokens": 120}})
    );
    // The provider got a Responses request, streamed.
    let seen = gw.stub.seen.lock().await.clone();
    assert_eq!(seen[0].path, "/responses");
    assert_eq!(seen[0].body["model"], "json-model");
    assert_eq!(seen[0].body["stream"], true);
    assert_eq!(seen[0].body["max_output_tokens"], 256);
    assert_eq!(
        seen[0].body["input"],
        json!([{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}])
    );
    let usage = gw.usage.wait_for(1).await;
    assert_eq!(usage[0].operation, "messages");
    assert_eq!(usage[0].account_id, "acc_test");
    assert_eq!(
        (
            usage[0].prompt_tokens,
            usage[0].cached_tokens,
            usage[0].completion_tokens,
            usage[0].reasoning_tokens
        ),
        (1000, 400, 500, Some(120))
    );
}

#[tokio::test]
async fn a_streamed_answer_follows_anthropics_event_order() {
    let gw = start(Options::default()).await;
    gw.stub.gate.notify_one();
    let mut body = call("m-stream");
    body["stream"] = json!(true);
    let response = gw.post(MESSAGES, &body).send().await.unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["content-type"], "text/event-stream");
    assert_eq!(response.headers()["cache-control"], "no-cache");
    let events = events(&response.text().await.unwrap());
    assert_eq!(
        names(&events),
        [
            "message_start",
            "ping",
            "content_block_start",
            "content_block_delta",
            "content_block_stop",
            "message_delta",
            "message_stop"
        ]
    );
    assert_eq!(events[0]["message"]["content"], json!([]));
    assert_eq!(events[0]["message"]["model"], "m-stream");
    assert_eq!(
        events[2]["content_block"],
        json!({"type": "text", "text": ""})
    );
    assert_eq!(
        events[3]["delta"],
        json!({"type": "text_delta", "text": "the answer"})
    );
    assert_eq!(events[5]["delta"]["stop_reason"], "end_turn");
    assert_eq!(events[5]["usage"]["input_tokens"], 600);
    assert_eq!(events[5]["usage"]["output_tokens"], 500);
    let usage = gw.usage.wait_for(1).await;
    assert_eq!(
        (usage[0].operation, usage[0].prompt_tokens),
        ("messages", 1000)
    );
    assert!(
        usage[0].first_token_ms.is_some(),
        "a streamed call times its first chunk"
    );
}

#[tokio::test]
async fn a_tool_use_round_trip_crosses_to_any_provider_wire() {
    // An Anthropic provider behind the gateway: Messages in, Responses inside, Messages upstream.
    let gw = anthropic_upstream(&["tools", "json"]).await;
    gw.stub.gate.notify_one();
    let tools = json!([{"name": "get_weather", "description": "The weather in a city",
        "input_schema": {"type": "object", "properties": {"city": {"type": "string"}}, "required": ["city"]}}]);
    let mut first = call("m-tools");
    first["tools"] = tools.clone();
    first["tool_choice"] = json!({"type": "tool", "name": "get_weather"});
    let response = gw.post(MESSAGES, &first).send().await.unwrap();
    assert_eq!(response.status(), 200);
    let message: Value = response.json().await.unwrap();
    assert_eq!(message["stop_reason"], "tool_use");
    assert_eq!(
        message["content"],
        json!([{"type": "tool_use", "id": "toolu_1", "name": "get_weather", "input": {"city": "Paris"}}])
    );
    let upstream = gw.stub.seen.lock().await[0].body.clone();
    assert_eq!(upstream["tools"][0]["name"], "get_weather");
    assert_eq!(
        upstream["tools"][0]["input_schema"]["required"],
        json!(["city"])
    );
    assert_eq!(
        upstream["tool_choice"],
        json!({"type": "tool", "name": "get_weather"})
    );

    // The caller runs the tool and sends the answer back, with the assistant's turn as it came.
    let mut second = call("m-json");
    second["tools"] = tools;
    second["messages"] = json!([
        {"role": "user", "content": "weather in Paris?"},
        {"role": "assistant", "content": message["content"]},
        {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_1", "content": "sunny, 21 C"}]}
    ]);
    let response = gw.post(MESSAGES, &second).send().await.unwrap();
    assert_eq!(response.status(), 200);
    let upstream = gw.stub.seen.lock().await[1].body.clone();
    assert_eq!(
        upstream["messages"],
        json!([
            {"role": "user", "content": [{"type": "text", "text": "weather in Paris?"}]},
            {"role": "assistant", "content": [{"type": "tool_use", "id": "toolu_1", "name": "get_weather", "input": {"city": "Paris"}}]},
            {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_1", "content": "sunny, 21 C"}]}
        ])
    );
    let usage = gw.usage.wait_for(2).await;
    assert!(usage.iter().all(|u| u.operation == "messages"));
    // Anthropic's three input counts are summed into the record and split back for the caller.
    assert_eq!(
        (usage[0].prompt_tokens, usage[0].cache_write_tokens),
        (1000, 100)
    );
}

#[tokio::test]
async fn a_streamed_tool_call_and_thinking_are_blocks_of_their_own() {
    let gw = anthropic_upstream(&["think", "tools"]).await;
    for model in ["m-think", "m-tools"] {
        gw.stub.gate.notify_one();
        let mut body = call(model);
        body["stream"] = json!(true);
        body["thinking"] = json!({"type": "adaptive"});
        let response = gw.post(MESSAGES, &body).send().await.unwrap();
        let events = events(&response.text().await.unwrap());
        let blocks: Vec<&str> = events
            .iter()
            .filter_map(|e| e["content_block"]["type"].as_str())
            .collect();
        let indexes: Vec<u64> = events
            .iter()
            .filter(|e| e["type"] == "content_block_start")
            .map(|e| e["index"].as_u64().unwrap())
            .collect();
        if model == "m-think" {
            assert_eq!(blocks, ["thinking", "text"]);
            assert_eq!(indexes, [0, 1]);
        } else {
            assert_eq!(blocks, ["tool_use"]);
            let json: String = events
                .iter()
                .filter_map(|e| e["delta"]["partial_json"].as_str())
                .collect();
            assert_eq!(json, "{\"city\":\"Paris\"}");
            let delta = events
                .iter()
                .find(|e| e["type"] == "message_delta")
                .unwrap();
            assert_eq!(delta["delta"]["stop_reason"], "tool_use");
        }
        assert_eq!(names(&events).last(), Some(&"message_stop"));
    }
}

#[tokio::test]
async fn the_budget_refuses_with_the_same_statuses_in_anthropics_shape() {
    let exhausted: Arc<dyn BudgetSource> = Arc::new(FixedBudget(Ok(BudgetDecision::Exhausted)));
    let unknown: Arc<dyn BudgetSource> = Arc::new(FixedBudget(Err(BudgetUnavailable)));
    for (source, status, kind, code) in [
        (exhausted, 402, "billing_error", "budget_exhausted"),
        (unknown, 503, "api_error", "budget_unavailable"),
    ] {
        let gw = start(Options {
            budget: Some((BudgetMode::Enforce, source)),
            ..Options::default()
        })
        .await;
        let response = gw.post(MESSAGES, &call("m-json")).send().await.unwrap();
        assert_eq!(response.status(), status);
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["type"], "error");
        assert_eq!(body["error"]["type"], kind);
        assert_eq!(body["error"]["details"]["error_code"], code);
        assert!(body["error"]["message"].as_str().is_some());
        assert!(
            gw.stub.seen.lock().await.is_empty(),
            "a refused call never reaches the provider"
        );
        assert!(gw.usage.events().await.is_empty());
    }
}

#[tokio::test]
async fn every_refusal_is_in_anthropics_error_shape() {
    let gw = start(Options::default()).await;
    let error = |body: Value| (body["type"].clone(), body["error"]["type"].clone());

    // No edge identity: 401, whatever the body.
    let response = gw
        .client
        .post(format!("{}{MESSAGES}", gw.base))
        .body("not json")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 401);
    assert_eq!(
        error(response.json().await.unwrap()),
        (json!("error"), json!("authentication_error"))
    );

    let cases = [
        (json!({"model": "m-json"}), 400, "invalid_request_error"),
        (call("no-such-model"), 404, "not_found_error"),
        (
            json!({"model": "m-json", "max_tokens": 8, "messages": [{"role": "user", "content": "hi"}],
                "tools": [{"type": "web_search_20250305", "name": "web_search"}]}),
            400,
            "invalid_request_error",
        ),
        // The provider's own 429 keeps its status and its message.
        (call("m-fail"), 429, "rate_limit_error"),
    ];
    for (body, status, kind) in cases {
        let response = gw.post(MESSAGES, &body).send().await.unwrap();
        assert_eq!(response.status(), status, "{body}");
        let body: Value = response.json().await.unwrap();
        assert_eq!(error(body.clone()), (json!("error"), json!(kind)));
        if status == 429 {
            assert_eq!(body["error"]["message"], "slow down");
        }
    }
    assert!(gw.usage.events().await.is_empty(), "no refusal is metered");
}

#[tokio::test]
async fn a_failure_mid_answer_is_an_error_event_or_a_502() {
    let gw = anthropic_upstream(&["error", "cut"]).await;
    gw.stub.gate.notify_one();
    let mut body = call("m-error");
    body["stream"] = json!(true);
    let response = gw.post(MESSAGES, &body).send().await.unwrap();
    assert_eq!(response.status(), 200, "the stream had begun");
    let events = events(&response.text().await.unwrap());
    let last = events.last().unwrap();
    assert_eq!(last["type"], "error");
    assert_eq!(last["error"]["type"], "api_error");
    assert!(!names(&events).contains(&"message_stop"));

    gw.stub.gate.notify_one();
    let response = gw.post(MESSAGES, &call("m-cut")).send().await.unwrap();
    assert_eq!(response.status(), 502);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["type"], "error");
    assert_eq!(body["error"]["type"], "api_error");
}

#[tokio::test]
async fn a_stop_sequence_cuts_the_text_and_the_call_is_still_metered() {
    let gw = start(Options::default()).await;
    let mut body = call("m-json");
    body["stop_sequences"] = json!(["swer", "never"]);
    let message: Value = gw
        .post(MESSAGES, &body)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        message["content"],
        json!([{"type": "text", "text": "the an"}])
    );
    assert_eq!(message["stop_reason"], "stop_sequence");
    assert_eq!(message["stop_sequence"], "swer");
    assert!(
        gw.stub.seen.lock().await[0].body.get("stop").is_none(),
        "the gateway applies it"
    );
    assert_eq!(gw.usage.wait_for(1).await[0].completion_tokens, 500);
}

#[tokio::test]
async fn the_model_list_is_the_catalogue_in_anthropics_shape() {
    let gw = start(Options::default()).await;
    let get = |path: String| {
        let client = gw.client.clone();
        let url = format!("{}{path}", gw.base);
        async move { client.get(url).send().await.unwrap() }
    };
    let list: Value = get("/anthropic/v1/models".into())
        .await
        .json()
        .await
        .unwrap();
    let ids: Vec<&str> = list["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, ["m-fail", "m-json", "m-late-fail", "m-stream"]);
    assert_eq!(list["has_more"], false);
    assert_eq!(list["first_id"], "m-fail");
    assert_eq!(list["last_id"], "m-stream");
    let model = &list["data"][1];
    assert_eq!(model["type"], "model");
    assert_eq!(model["display_name"], "Test m-json");
    assert_eq!(model["created_at"], "2026-09-21T14:13:20Z");
    assert_eq!(model["max_input_tokens"], 262_144);
    assert_eq!(model["max_tokens"], 16_384);

    let page: Value = get("/anthropic/v1/models?limit=2&after_id=m-fail".into())
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(page["first_id"], "m-json");
    assert_eq!(page["last_id"], "m-late-fail");
    assert_eq!(page["has_more"], true);

    let one: Value = get("/anthropic/v1/models/m-json".into())
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(one["id"], "m-json");
    let missing = get("/anthropic/v1/models/nope".into()).await;
    assert_eq!(missing.status(), 404);
    let body: Value = missing.json().await.unwrap();
    assert_eq!(body["error"]["type"], "not_found_error");
}
