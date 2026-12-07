//! The legacy Chat Completions front door (`POST /openai/v1/chat/completions`, the owner's decision of 2026-12-04)
//! against the gateway's stub providers: the request translation, a whole and a streamed answer, tool calls,
//! reasoning, the usage chunk, the refusals, the two legacy headers on every answer, and a call through identity and
//! the balance gate. The usage records are the same as on `/openai/v1/responses`, with `operation` of
//! `chat_completions_legacy`.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "common.rs"]
mod common;

use std::collections::BTreeMap;
use std::sync::Arc;

use adam_gateway::budget::{BudgetDecision, BudgetMode, BudgetSource, BudgetUnavailable};
use adam_gateway::catalogue::ModelEntry;
use adam_gateway::chat::ChatFlavour;
use adam_gateway::completions::{Ask, Assembler, accumulate, to_responses_request};
use adam_gateway::config::ModelLimitSection;
use adam_gateway::event::{Ending, Event};
use adam_gateway::testkit::FixedBudget;
use adam_gateway::tokens::{ResponseMeta, Usage};
use adam_request_verify::testkit::{FixedClock, MemoryStore};
use common::{Harness, LimitsSetup, Options, entry, start};
use serde_json::{Value, json};

const CHAT: &str = "/openai/v1/chat/completions";
const DEPRECATION: &str = "@1796342400";
const LINK: &str = "</openai/v1/responses>; rel=\"successor-version\"";

fn call(model: &str) -> Value {
    json!({"model": model, "messages": [{"role": "user", "content": "hi"}]})
}

fn assert_legacy(response: &reqwest::Response) {
    assert_eq!(response.headers()["deprecation"], DEPRECATION);
    assert_eq!(response.headers()["link"], LINK);
}

/// The `data:` payloads of an SSE body, `[DONE]` kept as a string.
fn data(body: &str) -> Vec<String> {
    body.split("\n\n")
        .filter(|block| !block.trim().is_empty())
        .map(|block| {
            block
                .strip_prefix("data: ")
                .unwrap_or_else(|| panic!("not a data line: {block}"))
                .to_owned()
        })
        .collect()
}

fn chunks(body: &str) -> Vec<Value> {
    let data = data(body);
    assert_eq!(data.last().map(String::as_str), Some("[DONE]"));
    data[..data.len() - 1]
        .iter()
        .map(|d| serde_json::from_str(d).unwrap())
        .collect()
}

fn chat_upstream(models: &[&str]) -> Options {
    Options {
        chat: Some(ChatFlavour::default()),
        models: Some(
            models
                .iter()
                .map(|n| entry(&format!("m-{n}"), &format!("{n}-model"), &["text"]))
                .collect::<Vec<ModelEntry>>(),
        ),
        ..Options::default()
    }
}

#[test]
fn a_chat_request_becomes_the_gateways_responses_request() {
    let (request, ask) = to_responses_request(&json!({
        "model": "m", "stream": true, "stream_options": {"include_usage": true},
        "max_completion_tokens": 64, "temperature": 0.5, "top_p": 0.9, "stop": ["a", "b"],
        "parallel_tool_calls": false, "user": "u-1", "reasoning_effort": "low", "seed": 7, "n": 1,
        "metadata": {"k": "v"}, "store": false, "frequency_penalty": 0,
        "response_format": {"type": "json_schema", "json_schema": {"name": "x", "schema": {"type": "object"}, "strict": true}},
        "tools": [{"type": "function", "function": {"name": "get_weather", "description": "d", "parameters": {"type": "object"}}}],
        "tool_choice": {"type": "function", "function": {"name": "get_weather"}},
        "messages": [
            {"role": "system", "content": "be brief"},
            {"role": "developer", "content": [{"type": "text", "text": "more"}]},
            {"role": "user", "content": [{"type": "text", "text": "look"}, {"type": "image_url", "image_url": {"url": "https://x/y.png", "detail": "low"}}]},
            {"role": "assistant", "content": "calling", "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "get_weather", "arguments": "{\"city\":\"Paris\"}"}}]},
            {"role": "tool", "tool_call_id": "c1", "content": "sunny"}
        ]
    }))
    .unwrap();
    assert_eq!(
        ask,
        Ask {
            stream: true,
            include_usage: true,
            stop: vec!["a".into(), "b".into()]
        }
    );
    assert_eq!(
        request,
        json!({
            "model": "m", "stream": true, "store": false, "max_output_tokens": 64, "temperature": 0.5, "top_p": 0.9,
            "parallel_tool_calls": false, "user": "u-1", "reasoning": {"effort": "low", "summary": "auto"},
            "text": {"format": {"type": "json_schema", "name": "x", "schema": {"type": "object"}, "strict": true}},
            "tools": [{"type": "function", "name": "get_weather", "description": "d", "parameters": {"type": "object"}, "strict": false}],
            "tool_choice": {"type": "function", "name": "get_weather"},
            "input": [
                {"type": "message", "role": "system", "content": [{"type": "input_text", "text": "be brief"}]},
                {"type": "message", "role": "developer", "content": [{"type": "input_text", "text": "more"}]},
                {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "look"},
                    {"type": "input_image", "image_url": "https://x/y.png", "detail": "low"}]},
                {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "calling"}]},
                {"type": "function_call", "call_id": "c1", "name": "get_weather", "arguments": "{\"city\":\"Paris\"}"},
                {"type": "function_call_output", "call_id": "c1", "output": "sunny"}
            ]
        })
    );
}

#[test]
fn every_field_the_door_cannot_carry_is_refused_with_a_stable_code() {
    let cases = [
        (json!({"n": 2}), "unsupported_parameter", "n"),
        (
            json!({"logprobs": true}),
            "unsupported_parameter",
            "logprobs",
        ),
        (
            json!({"frequency_penalty": 0.5}),
            "unsupported_parameter",
            "frequency_penalty",
        ),
        (
            json!({"audio": {"voice": "x"}}),
            "unsupported_parameter",
            "audio",
        ),
        (
            json!({"functions": []}),
            "unsupported_parameter",
            "functions",
        ),
        (
            json!({"service_tier": "flex"}),
            "unsupported_parameter",
            "service_tier",
        ),
        (
            json!({"tools": [{"type": "custom", "custom": {"name": "x"}}]}),
            "unsupported_parameter",
            "tools",
        ),
        (
            json!({"tool_choice": {"type": "allowed_tools"}}),
            "unsupported_parameter",
            "tool_choice",
        ),
        (
            json!({"previous_response_id": "resp_1"}),
            "server_state_unsupported",
            "previous_response_id",
        ),
        (
            json!({"conversation": "conv_1"}),
            "server_state_unsupported",
            "conversation",
        ),
        (
            json!({"background": true}),
            "server_state_unsupported",
            "background",
        ),
        (json!({"store": true}), "server_state_unsupported", "store"),
        (json!({"frobnicate": 1}), "unknown_parameter", "frobnicate"),
        (
            json!({"stream_options": {"include_usage": true}}),
            "invalid_parameter",
            "stream_options",
        ),
        (
            json!({"stream": true, "stream_options": {"x": 1}}),
            "unknown_parameter",
            "stream_options.x",
        ),
        (json!({"max_tokens": 0}), "invalid_parameter", "max_tokens"),
        (
            json!({"max_tokens": 5, "max_completion_tokens": 6}),
            "invalid_parameter",
            "max_tokens",
        ),
        (
            json!({"stop": ["a", "b", "c", "d", "e"]}),
            "invalid_parameter",
            "stop",
        ),
        (json!({"messages": []}), "invalid_parameter", "messages"),
        (
            json!({"messages": [{"role": "function", "content": "x"}]}),
            "unsupported_parameter",
            "messages[0].role",
        ),
        (
            json!({"messages": [{"role": "user", "content": [{"type": "input_audio"}]}]}),
            "unsupported_parameter",
            "messages[0].content",
        ),
        (
            json!({"messages": [{"role": "user", "content": "x", "extra": 1}]}),
            "unknown_parameter",
            "messages[0].extra",
        ),
    ];
    for (extra, code, param) in cases {
        let mut body = call("m");
        body.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let error = to_responses_request(&body).expect_err(&body.to_string());
        let shown = error.openai_body();
        assert_eq!(shown["error"]["code"], code, "{body}");
        assert_eq!(shown["error"]["param"], param, "{body}");
        assert_eq!(shown["error"]["type"], "invalid_request_error");
        assert_eq!(error.status(), 400);
    }
}

#[test]
fn a_long_unknown_field_name_is_cut_and_made_safe() {
    let mut body = call("m");
    body[format!("x\n{}", "y".repeat(200))] = json!(1);
    let shown = to_responses_request(&body).unwrap_err().openai_body();
    let param = shown["error"]["param"].as_str().unwrap();
    assert!(param.len() <= 64 && !param.contains('\n'));
}

#[test]
fn the_assembler_maps_the_endings_and_stops() {
    let done = |ending, reasons: &[&str]| Event::Done {
        ending,
        meta: ResponseMeta {
            finish_reasons: reasons.iter().map(|r| (*r).to_owned()).collect(),
            usage: Some(Usage {
                input_tokens: 3,
                output_tokens: 4,
                total_tokens: 7,
                ..Usage::default()
            }),
            ..ResponseMeta::default()
        },
    };
    let finish = |events: Vec<Event>, ask: Ask| {
        let mut assembler = Assembler::new(&ask, "m".into());
        let mut out = Vec::new();
        assembler.start(&mut out);
        for event in events {
            assembler.on_event(event, &mut out);
        }
        out
    };
    let reason = |out: &[Value]| {
        out.iter()
            .find_map(|c| c["choices"][0]["finish_reason"].as_str().map(str::to_owned))
            .unwrap()
    };
    let plain = Ask::default();
    assert_eq!(
        reason(&finish(vec![done(Ending::Completed, &[])], plain.clone())),
        "stop"
    );
    assert_eq!(
        reason(&finish(vec![done(Ending::Length, &[])], plain.clone())),
        "length"
    );
    assert_eq!(
        reason(&finish(
            vec![done(Ending::Incomplete, &["content_filter"])],
            plain.clone()
        )),
        "content_filter"
    );
    let tool = Event::ToolCall {
        call_id: "c".into(),
        name: "f".into(),
        arguments: "{}".into(),
    };
    assert_eq!(
        reason(&finish(
            vec![tool, done(Ending::Completed, &[])],
            plain.clone()
        )),
        "tool_calls"
    );
    // A stop sequence cuts the text, ends with `stop` and drops what follows.
    let stopped = Ask {
        stop: vec!["wer".into()],
        ..Ask::default()
    };
    let out = finish(
        vec![
            Event::Text("the ans".into()),
            Event::Text("wer more".into()),
            done(Ending::Length, &[]),
        ],
        stopped,
    );
    let whole = accumulate(&out).unwrap();
    assert_eq!(whole["choices"][0]["message"]["content"], "the ans");
    assert_eq!(whole["choices"][0]["finish_reason"], "stop");
    assert_eq!(whole["usage"]["total_tokens"], 7);
}

#[tokio::test]
async fn a_whole_answer_is_one_chat_completion_with_the_legacy_headers_and_the_usage_record() {
    let gw = start(Options::default()).await;
    let mut body = call("m-json");
    body["max_tokens"] = json!(256);
    body["messages"] =
        json!([{"role": "system", "content": "be brief"}, {"role": "user", "content": "hi"}]);
    let response = gw.post(CHAT, &body).send().await.unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["content-type"], "application/json");
    assert_legacy(&response);
    let completion: Value = response.json().await.unwrap();
    assert_eq!(completion["object"], "chat.completion");
    assert!(completion["id"].as_str().unwrap().starts_with("chatcmpl-"));
    assert_eq!(completion["model"], "m-json");
    assert_eq!(completion["choices"][0]["index"], 0);
    assert_eq!(
        completion["choices"][0]["message"],
        json!({"role": "assistant", "content": "the answer", "refusal": null})
    );
    assert_eq!(completion["choices"][0]["finish_reason"], "stop");
    assert_eq!(
        completion["usage"],
        json!({"prompt_tokens": 1000, "completion_tokens": 500, "total_tokens": 1500,
            "prompt_tokens_details": {"cached_tokens": 400}, "completion_tokens_details": {"reasoning_tokens": 120}})
    );
    let seen = gw.stub.seen.lock().await.clone();
    assert_eq!(seen[0].path, "/responses");
    assert_eq!(seen[0].body["model"], "json-model");
    assert_eq!(seen[0].body["stream"], true);
    assert_eq!(seen[0].body["store"], false);
    assert_eq!(seen[0].body["max_output_tokens"], 256);
    assert_eq!(seen[0].body["input"][0]["role"], "system");
    let usage = gw.usage.wait_for(1).await;
    assert_eq!(usage[0].operation, "chat_completions_legacy");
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
    // The Responses door is not legacy and says nothing of it.
    let responses = gw
        .post(
            "/openai/v1/responses",
            &json!({"model": "m-json", "input": "hi"}),
        )
        .send()
        .await
        .unwrap();
    assert!(
        responses.headers().get("deprecation").is_none()
            && responses.headers().get("link").is_none()
    );
}

#[tokio::test]
async fn a_streamed_answer_ends_with_done_and_the_usage_chunk_only_when_asked() {
    let gw = start(Options::default()).await;
    for include_usage in [true, false] {
        gw.stub.gate.notify_one();
        let mut body = call("m-stream");
        body["stream"] = json!(true);
        if include_usage {
            body["stream_options"] = json!({"include_usage": true});
        }
        let response = gw.post(CHAT, &body).send().await.unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(response.headers()["content-type"], "text/event-stream");
        assert_eq!(response.headers()["cache-control"], "no-cache");
        assert_legacy(&response);
        let text = response.text().await.unwrap();
        assert!(text.ends_with("data: [DONE]\n\n"));
        let chunks = chunks(&text);
        assert!(
            chunks
                .iter()
                .all(|c| c["object"] == "chat.completion.chunk" && c["model"] == "m-stream")
        );
        assert_eq!(
            chunks[0]["choices"][0]["delta"],
            json!({"role": "assistant", "content": ""})
        );
        assert_eq!(
            chunks[1]["choices"][0]["delta"],
            json!({"content": "the answer"})
        );
        let last = chunks.last().unwrap();
        if include_usage {
            assert_eq!(last["choices"], json!([]));
            assert_eq!(last["usage"]["prompt_tokens"], 1000);
            assert_eq!(last["usage"]["completion_tokens"], 500);
            let finish = &chunks[chunks.len() - 2];
            assert_eq!(finish["choices"][0]["finish_reason"], "stop");
            assert_eq!(finish["usage"], Value::Null);
        } else {
            assert_eq!(last["choices"][0]["finish_reason"], "stop");
            assert!(
                chunks.iter().all(|c| c.get("usage").is_none()),
                "no usage unless asked"
            );
        }
    }
    let usage = gw.usage.wait_for(2).await;
    assert!(
        usage
            .iter()
            .all(|u| u.operation == "chat_completions_legacy" && u.prompt_tokens == 1000)
    );
    assert!(usage[0].first_token_ms.is_some());
}

#[tokio::test]
async fn reasoning_comes_back_as_reasoning_content() {
    let gw = start(chat_upstream(&["think"])).await;
    gw.stub.gate.notify_one();
    let mut body = call("m-think");
    body["stream"] = json!(true);
    body["reasoning_effort"] = json!("low");
    let text = gw
        .post(CHAT, &body)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let chunks = chunks(&text);
    let reasoning: String = chunks
        .iter()
        .filter_map(|c| c["choices"][0]["delta"]["reasoning_content"].as_str())
        .collect();
    assert_eq!(reasoning, "let me think");
    let content: String = chunks
        .iter()
        .filter_map(|c| c["choices"][0]["delta"]["content"].as_str())
        .collect();
    assert_eq!(content, "the answer");
    assert_eq!(gw.stub.seen.lock().await[0].body["reasoning_effort"], "low");

    gw.stub.gate.notify_one();
    let whole: Value = gw
        .post(CHAT, &call("m-think"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        whole["choices"][0]["message"]["reasoning_content"],
        "let me think"
    );
    assert_eq!(whole["choices"][0]["message"]["content"], "the answer");
}

#[tokio::test]
async fn tool_calls_are_deltas_and_then_tool_calls_on_the_message() {
    let gw = start(chat_upstream(&["tools", "json"])).await;
    let tools = json!([{"type": "function", "function": {"name": "get_weather", "description": "The weather in a city",
        "parameters": {"type": "object", "properties": {"city": {"type": "string"}}, "required": ["city"]}}}]);

    gw.stub.gate.notify_one();
    let mut streamed = call("m-tools");
    streamed["stream"] = json!(true);
    streamed["tools"] = tools.clone();
    streamed["tool_choice"] = json!({"type": "function", "function": {"name": "get_weather"}});
    let text = gw
        .post(CHAT, &streamed)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let chunks = chunks(&text);
    let call_delta = chunks
        .iter()
        .find_map(|c| c["choices"][0]["delta"]["tool_calls"].get(0))
        .unwrap();
    assert_eq!(
        call_delta,
        &json!({"index": 0, "id": "call_1", "type": "function", "function": {"name": "get_weather", "arguments": "{\"city\":\"Paris\"}"}})
    );
    assert_eq!(
        chunks.last().unwrap()["choices"][0]["finish_reason"],
        "tool_calls"
    );
    let upstream = gw.stub.seen.lock().await[0].body.clone();
    assert_eq!(upstream["tools"][0]["function"]["name"], "get_weather");
    assert_eq!(
        upstream["tool_choice"],
        json!({"type": "function", "function": {"name": "get_weather"}})
    );

    gw.stub.gate.notify_one();
    let mut whole = call("m-tools");
    whole["tools"] = tools.clone();
    let message: Value = gw
        .post(CHAT, &whole)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(message["choices"][0]["finish_reason"], "tool_calls");
    assert_eq!(message["choices"][0]["message"]["content"], Value::Null);
    assert_eq!(
        message["choices"][0]["message"]["tool_calls"],
        json!([{"id": "call_1", "type": "function", "function": {"name": "get_weather", "arguments": "{\"city\":\"Paris\"}"}}])
    );

    // The caller runs the tool and sends the answer back, with the assistant's turn as it came.
    let mut second = call("m-json");
    second["tools"] = tools;
    second["messages"] = json!([
        {"role": "user", "content": "weather in Paris?"},
        message["choices"][0]["message"].clone(),
        {"role": "tool", "tool_call_id": "call_1", "content": "sunny, 21 C"}
    ]);
    let response = gw.post(CHAT, &second).send().await.unwrap();
    assert_eq!(response.status(), 200);
    let upstream = gw.stub.seen.lock().await[2].body.clone();
    assert_eq!(
        upstream["messages"],
        json!([
            {"role": "user", "content": "weather in Paris?"},
            {"role": "assistant", "content": null, "tool_calls": [{"id": "call_1", "type": "function",
                "function": {"name": "get_weather", "arguments": "{\"city\":\"Paris\"}"}}]},
            {"role": "tool", "tool_call_id": "call_1", "content": "sunny, 21 C"}
        ])
    );
    let usage = gw.usage.wait_for(3).await;
    assert!(
        usage
            .iter()
            .all(|u| u.operation == "chat_completions_legacy")
    );
}

#[tokio::test]
async fn a_stop_sequence_cuts_the_text_and_the_call_is_still_metered() {
    let gw = start(Options::default()).await;
    let mut body = call("m-json");
    body["stop"] = json!("swer");
    let completion: Value = gw
        .post(CHAT, &body)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(completion["choices"][0]["message"]["content"], "the an");
    assert_eq!(completion["choices"][0]["finish_reason"], "stop");
    assert!(
        gw.stub.seen.lock().await[0].body.get("stop").is_none(),
        "the gateway applies it"
    );
    assert_eq!(gw.usage.wait_for(1).await[0].completion_tokens, 500);
}

#[tokio::test]
async fn a_failure_mid_answer_is_an_error_object_or_a_502() {
    let gw = start(chat_upstream(&["error", "cut"])).await;
    gw.stub.gate.notify_one();
    let mut body = call("m-error");
    body["stream"] = json!(true);
    let response = gw.post(CHAT, &body).send().await.unwrap();
    assert_eq!(response.status(), 200, "the stream had begun");
    assert_legacy(&response);
    let text = response.text().await.unwrap();
    assert!(!text.contains("[DONE]"));
    let last: Value = serde_json::from_str(data(&text).last().unwrap()).unwrap();
    assert_eq!(last["error"]["type"], "upstream_error");

    gw.stub.gate.notify_one();
    let response = gw.post(CHAT, &call("m-cut")).send().await.unwrap();
    assert_eq!(response.status(), 502);
    assert_legacy(&response);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["error"]["type"], "upstream_error");
}

#[tokio::test]
async fn every_refusal_keeps_the_openai_shape_and_carries_the_legacy_headers() {
    let gw = start(Options::default()).await;
    let mut tooling = call("m-json");
    tooling["tools"] = json!([{"type": "custom", "custom": {"name": "x"}}]);
    let cases = [
        (json!({"model": "m-json"}), 400, "invalid_parameter"),
        (json!({"messages": []}), 400, "invalid_request"),
        (call("no-such-model"), 404, "model_not_found"),
        (tooling, 400, "unsupported_parameter"),
        // The provider's own 429 keeps its status and its message.
        (call("m-fail"), 429, ""),
    ];
    for (body, status, code) in cases {
        let response = gw.post(CHAT, &body).send().await.unwrap();
        assert_eq!(response.status(), status, "{body}");
        assert_legacy(&response);
        let body: Value = response.json().await.unwrap();
        if status == 429 {
            assert_eq!(body["error"]["message"], "slow down");
        } else {
            assert_eq!(body["error"]["code"], code);
            assert!(
                body["error"]["message"].as_str().is_some() && body["error"].get("param").is_some()
            );
        }
    }
    // No edge identity: 401, whatever the body.
    let response = gw
        .client
        .post(format!("{}{CHAT}", gw.base))
        .body("not json")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 401);
    assert_legacy(&response);
    assert_eq!(
        response.json::<Value>().await.unwrap()["error"]["code"],
        "missing_identity"
    );
    // A body that is not JSON, and a method the route does not take.
    let response = gw
        .client
        .post(format!("{}{CHAT}", gw.base))
        .header("x-edge-verified", "1")
        .header("x-account-id", "acc_test")
        .body("not json")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 400);
    assert_legacy(&response);
    let response = gw
        .client
        .get(format!("{}{CHAT}", gw.base))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 405);
    assert_legacy(&response);
    assert!(gw.usage.events().await.is_empty(), "no refusal is metered");
    // Another path says nothing of it.
    let models = gw
        .client
        .get(format!("{}/openai/v1/models", gw.base))
        .send()
        .await
        .unwrap();
    assert!(models.headers().get("deprecation").is_none());
}

#[tokio::test]
async fn identity_and_the_balance_gate_decide_before_the_provider() {
    let allowed: Arc<dyn BudgetSource> = Arc::new(FixedBudget(Ok(BudgetDecision::Allowed)));
    let gw = start(Options {
        budget: Some((BudgetMode::Enforce, allowed)),
        ..Options::default()
    })
    .await;
    let response = gw
        .client
        .post(format!("{}{CHAT}", gw.base))
        .header("x-edge-verified", "1")
        .header("x-account-id", "acc_other")
        .header("x-edge-kind", "web")
        .json(&call("m-json"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_legacy(&response);
    let usage = gw.usage.wait_for(1).await;
    assert_eq!(
        (usage[0].account_id.as_str(), usage[0].operation),
        ("acc_other", "chat_completions_legacy")
    );
    assert_eq!(usage[0].azp.as_deref(), Some("web"));

    let exhausted: Arc<dyn BudgetSource> = Arc::new(FixedBudget(Ok(BudgetDecision::Exhausted)));
    let unknown: Arc<dyn BudgetSource> = Arc::new(FixedBudget(Err(BudgetUnavailable)));
    for (source, status, kind, code) in [
        (exhausted, 402, "insufficient_quota", "budget_exhausted"),
        (unknown, 503, "service_unavailable", "budget_unavailable"),
    ] {
        let gw = start(Options {
            budget: Some((BudgetMode::Enforce, source)),
            ..Options::default()
        })
        .await;
        let response = gw.post(CHAT, &call("m-json")).send().await.unwrap();
        assert_eq!(response.status(), status);
        assert_legacy(&response);
        let body: Value = response.json().await.unwrap();
        assert_eq!(
            (
                body["error"]["type"].as_str(),
                body["error"]["code"].as_str()
            ),
            (Some(kind), Some(code))
        );
        assert!(
            gw.stub.seen.lock().await.is_empty(),
            "a refused call never reaches the provider"
        );
        assert!(gw.usage.events().await.is_empty());
    }
}

#[tokio::test]
async fn the_model_rate_limit_answers_429_with_retry_after() {
    let gw: Harness = start(Options {
        limits: Some(LimitsSetup {
            window_secs: 60,
            default: None,
            models: BTreeMap::from([(
                "m-json".to_owned(),
                ModelLimitSection {
                    per_account: Some(1),
                    total: None,
                },
            )]),
            store: MemoryStore::new(),
            clock: FixedClock::at(1_900_000_050),
        }),
        ..Options::default()
    })
    .await;
    assert_eq!(
        gw.post(CHAT, &call("m-json"))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    let response = gw.post(CHAT, &call("m-json")).send().await.unwrap();
    assert_eq!(response.status(), 429);
    assert_legacy(&response);
    assert_eq!(response.headers()["retry-after"], "30");
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["error"]["code"], "rate_limit_exceeded");
}

/// A thinking model on the Responses wire (a llama.cpp server): the provider models of the stub's `rsn*` scripts.
fn thinking_upstream() -> Options {
    let names = [
        "rsn",
        "rsnstream",
        "rsn-summary",
        "rsnstream-summary",
        "rsn-nocount",
        "rsnstream-nocount",
        "rsn-plain",
        "rsnstream-plain",
    ];
    Options {
        models: Some(
            names
                .iter()
                .map(|n| entry(&format!("m-{n}"), &format!("{n}-model"), &["text"]))
                .collect::<Vec<ModelEntry>>(),
        ),
        ..Options::default()
    }
}

async fn whole_answer(gw: &common::Harness, model: &str) -> Value {
    gw.post(CHAT, &call(model))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap()
}

async fn streamed_answer(gw: &common::Harness, model: &str) -> Vec<Value> {
    gw.stub.gate.notify_one();
    let mut body = call(model);
    body["stream"] = json!(true);
    body["stream_options"] = json!({"include_usage": true});
    let text = gw
        .post(CHAT, &body)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    chunks(&text)
}

#[tokio::test]
async fn a_reasoning_item_of_a_responses_upstream_is_reasoning_content_of_the_whole_answer() {
    let gw = start(thinking_upstream()).await;
    let completion = whole_answer(&gw, "m-rsn").await;
    let message = &completion["choices"][0]["message"];
    // The item's `content` text is preferred to its `summary`, and the parts are joined with a newline.
    assert_eq!(message["reasoning_content"], "let me \nthink");
    assert_eq!(message["content"], "the answer");
    // With only a summary, the summary's parts are the reasoning.
    let completion = whole_answer(&gw, "m-rsn-summary").await;
    assert_eq!(
        completion["choices"][0]["message"]["reasoning_content"],
        "first\nsecond"
    );
}

#[tokio::test]
async fn a_streamed_reasoning_comes_before_the_content_in_order() {
    let gw = start(thinking_upstream()).await;
    for (model, reasoning) in [
        ("m-rsnstream", "let me think"),
        ("m-rsnstream-summary", "firstsecond"),
    ] {
        let chunks = streamed_answer(&gw, model).await;
        let deltas: Vec<(&str, &str)> = chunks
            .iter()
            .filter_map(|c| {
                let delta = &c["choices"][0]["delta"];
                delta["reasoning_content"]
                    .as_str()
                    .map(|t| ("reasoning_content", t))
                    .or_else(|| {
                        delta["content"]
                            .as_str()
                            .filter(|t| !t.is_empty())
                            .map(|t| ("content", t))
                    })
            })
            .collect();
        let first_content = deltas.iter().position(|(k, _)| *k == "content").unwrap();
        assert!(first_content > 0, "{model}: reasoning first: {deltas:?}");
        assert!(
            deltas[..first_content]
                .iter()
                .all(|(k, _)| *k == "reasoning_content")
                && deltas[first_content..].iter().all(|(k, _)| *k == "content"),
            "{model}: {deltas:?}"
        );
        let joined: String = deltas[..first_content].iter().map(|(_, t)| *t).collect();
        assert_eq!(joined, reasoning, "{model}");
        assert_eq!(deltas[first_content].1, "the answer", "{model}");
    }
}

#[tokio::test]
async fn an_answer_without_reasoning_has_no_reasoning_content_key() {
    let gw = start(thinking_upstream()).await;
    let completion = whole_answer(&gw, "m-rsn-plain").await;
    assert_eq!(
        completion["choices"][0]["message"],
        json!({"role": "assistant", "content": "the answer", "refusal": null})
    );
    let chunks = streamed_answer(&gw, "m-rsnstream-plain").await;
    assert!(
        chunks.iter().all(|c| c["choices"]
            .get(0)
            .is_none_or(|c| c["delta"].get("reasoning_content").is_none())),
        "no reasoning_content key on any chunk"
    );
    let folded = accumulate(&chunks).unwrap();
    assert!(
        folded["choices"][0]["message"]
            .get("reasoning_content")
            .is_none()
    );
}

#[tokio::test]
async fn reasoning_tokens_pass_through_when_the_upstream_counts_and_are_left_out_when_it_does_not()
{
    let gw = start(thinking_upstream()).await;
    // Counted: on Chat as `completion_tokens_details.reasoning_tokens`, and `completion_tokens` stays the upstream's.
    let counted = whole_answer(&gw, "m-rsn").await;
    assert_eq!(counted["usage"]["completion_tokens"], 500);
    assert_eq!(
        counted["usage"]["completion_tokens_details"],
        json!({"reasoning_tokens": 120})
    );
    let streamed = streamed_answer(&gw, "m-rsnstream").await;
    assert_eq!(
        streamed.last().unwrap()["usage"]["completion_tokens_details"],
        json!({"reasoning_tokens": 120})
    );
    // Not counted: the field is absent (unknown is not zero), on both forms.
    let uncounted = whole_answer(&gw, "m-rsn-nocount").await;
    assert_eq!(uncounted["usage"]["completion_tokens"], 500);
    assert!(
        uncounted["usage"]
            .get("completion_tokens_details")
            .is_none()
    );
    let streamed = streamed_answer(&gw, "m-rsnstream-nocount").await;
    assert!(
        streamed.last().unwrap()["usage"]
            .get("completion_tokens_details")
            .is_none()
    );
    // The billing quantities are the upstream's own, and the record's count is unknown, not zero.
    let usage = gw.usage.wait_for(4).await;
    let by_model = |m: &str| usage.iter().find(|u| u.model == m).unwrap();
    assert_eq!(by_model("m-rsn").reasoning_tokens, Some(120));
    assert_eq!(by_model("m-rsn-nocount").reasoning_tokens, None);
    assert!(usage.iter().all(|u| u.completion_tokens == 500));
}

#[tokio::test]
async fn the_responses_door_keeps_the_reasoning_item_and_its_token_count() {
    let gw = start(thinking_upstream()).await;
    for (model, counted) in [("m-rsn", true), ("m-rsn-nocount", false)] {
        let response: Value = gw
            .post(
                "/openai/v1/responses",
                &json!({"model": model, "input": "hi"}),
            )
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(response["output"][0]["type"], "reasoning");
        assert_eq!(response["output"][1]["type"], "message");
        if counted {
            assert_eq!(
                response["usage"]["output_tokens_details"]["reasoning_tokens"],
                120
            );
        } else {
            assert!(response["usage"].get("output_tokens_details").is_none());
        }
    }
}
