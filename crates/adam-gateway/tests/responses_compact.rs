//! `POST /openai/v1/responses/compact` and the `compaction` item (ADR-AG-0001, decision 9): passed through to a
//! Responses upstream that declares it, emulated with a summarising call on every other, and read back by a later create
//! before any upstream. The stubs are `common.rs`'s; the summary is what they answer, "the answer".
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "common.rs"]
mod common;

use std::sync::Arc;

use adam_gateway::anthropic::AnthropicSettings;
use adam_gateway::budget::{BudgetDecision, BudgetMode, BudgetSource};
use adam_gateway::chat::ChatFlavour;
use adam_gateway::compaction::{SUMMARY_INSTRUCTION, SUMMARY_REQUEST, decode};
use adam_gateway::provider::ResponsesEndpoint;
use adam_gateway::testkit::FixedBudget;
use base64::Engine as _;
use common::{Harness, Options, start};
use serde_json::{Value, json};

const COMPACT: &str = "/openai/v1/responses/compact";
const CREATE: &str = "/openai/v1/responses";

async fn responses(supports: Vec<ResponsesEndpoint>) -> Harness {
    start(Options {
        supports,
        ..Options::default()
    })
    .await
}

async fn chat() -> Harness {
    start(Options {
        chat: Some(ChatFlavour::default()),
        ..Options::default()
    })
    .await
}

async fn anthropic() -> Harness {
    start(Options {
        anthropic: Some(AnthropicSettings::default()),
        ..Options::default()
    })
    .await
}

fn conversation() -> Value {
    json!({"model": "m-json", "instructions": "be brief", "input": [
        {"type": "message", "role": "user", "content": "hello"},
        {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "hi"}]},
        {"role": "developer", "content": "a rule"},
        {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "and again"}]},
    ]})
}

async fn compact(harness: &Harness, body: &Value) -> (u16, Value) {
    let response = harness.post(COMPACT, body).send().await.unwrap();
    (
        response.status().as_u16(),
        response.json().await.unwrap_or(Value::Null),
    )
}

fn compaction_item(answer: &Value) -> &Value {
    answer["output"].as_array().unwrap().last().unwrap()
}

async fn last_seen(harness: &Harness) -> common::Seen {
    harness.stub.seen.lock().await.last().cloned().unwrap()
}

#[tokio::test]
async fn a_responses_upstream_that_declares_compact_gets_it_and_its_answer_comes_back() {
    let h = responses(vec![ResponsesEndpoint::Compact]).await;
    let (status, answer) = compact(&h, &conversation()).await;
    assert_eq!(status, 200);
    assert_eq!(answer["id"], "resp_cmp_upstream");
    assert_eq!(answer["object"], "response.compaction");
    assert_eq!(
        compaction_item(&answer)["encrypted_content"],
        "upstream-blob"
    );
    let seen = last_seen(&h).await;
    assert_eq!(seen.path, "/responses/compact");
    assert_eq!(seen.body["model"], "json-model");
    assert_eq!(seen.body["input"], conversation()["input"]);
    assert!(seen.headers["authorization"].starts_with("Bearer "));
    let events = h.usage.wait_for(1).await;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].operation, "compact");
    assert_eq!(
        (events[0].prompt_tokens, events[0].completion_tokens),
        (1200, 300)
    );
}

#[tokio::test]
async fn a_provider_error_of_a_passed_through_compact_comes_back_unmetered() {
    let h = responses(vec![ResponsesEndpoint::Compact]).await;
    let (status, body) = compact(&h, &json!({"model": "m-fail", "input": "hi"})).await;
    assert_eq!(status, 429);
    assert_eq!(body["error"]["message"], "slow down");
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(h.usage.events().await.is_empty());
}

/// What an emulated compact answers, whichever upstream did the summary.
async fn assert_emulated(h: &Harness) -> Value {
    let (status, answer) = compact(h, &conversation()).await;
    assert_eq!(status, 200, "{answer}");
    assert!(answer["id"].as_str().unwrap().starts_with("resp_"));
    assert_eq!(answer["object"], "response.compaction");
    assert!(answer["created_at"].as_u64().unwrap() > 1_700_000_000);
    // The user messages as they were, then one compaction item.
    let output = answer["output"].as_array().unwrap();
    assert_eq!(output.len(), 3);
    for (item, text) in output[..2].iter().zip(["hello", "and again"]) {
        assert_eq!(item["type"], "message");
        assert_eq!(item["role"], "user");
        assert!(item["id"].as_str().unwrap().starts_with("msg_"));
        assert_eq!(item["content"][0]["text"], text);
    }
    let item = compaction_item(&answer);
    assert_eq!(item["type"], "compaction");
    assert!(item["id"].as_str().unwrap().starts_with("cmp_"));
    let blob = item["encrypted_content"].as_str().unwrap();
    assert!(blob.starts_with("agc1."));
    assert_eq!(decode(blob).as_deref(), Some("the answer"));
    // The summarising call's usage, once, as `compact`.
    assert_eq!(answer["usage"]["input_tokens"], 1000);
    assert_eq!(answer["usage"]["output_tokens"], 500);
    let events = h.usage.wait_for(1).await;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].operation, "compact");
    assert_eq!(
        (events[0].prompt_tokens, events[0].completion_tokens),
        (1000, 500)
    );
    answer
}

#[tokio::test]
async fn a_chat_completions_upstream_is_asked_for_a_summary() {
    let h = chat().await;
    assert_emulated(&h).await;
    let seen = last_seen(&h).await;
    assert_eq!(seen.path, "/chat/completions");
    let messages = seen.body["messages"].as_array().unwrap();
    assert_eq!(messages[0]["role"], "system");
    assert_eq!(messages[0]["content"], SUMMARY_INSTRUCTION);
    // The conversation, its instructions first, then the closing request.
    assert_eq!(messages[1]["content"], "be brief");
    assert_eq!(messages[2]["content"], "hello");
    let last = messages.last().unwrap();
    assert_eq!(
        (last["role"].as_str(), &last["content"]),
        (Some("user"), &json!(SUMMARY_REQUEST))
    );
}

#[tokio::test]
async fn an_anthropic_upstream_is_asked_for_a_summary() {
    let h = anthropic().await;
    assert_emulated(&h).await;
    let seen = last_seen(&h).await;
    assert_eq!(seen.path, "/messages");
    let text = seen.body.to_string();
    assert!(text.contains(&json!(SUMMARY_INSTRUCTION).to_string()[1..40]));
    assert!(text.contains("hello") && text.contains(SUMMARY_REQUEST));
}

#[tokio::test]
async fn a_responses_upstream_that_does_not_declare_compact_is_asked_too() {
    let h = responses(vec![]).await;
    assert_emulated(&h).await;
    let seen = last_seen(&h).await;
    assert_eq!(seen.path, "/responses");
    assert_eq!(seen.body["instructions"], SUMMARY_INSTRUCTION);
    assert_eq!(seen.body["store"], false);
    assert!(seen.body.get("stream").is_none());
    // Declaring only the other endpoint changes nothing.
    let other = responses(vec![ResponsesEndpoint::InputTokens]).await;
    assert_emulated(&other).await;
    assert_eq!(last_seen(&other).await.path, "/responses");
}

/// The compaction item an emulated compact answered, with a user message after it.
async fn later_input(h: &Harness) -> Value {
    let (_, answer) = compact(h, &conversation()).await;
    let mut input = answer["output"].clone();
    input
        .as_array_mut()
        .unwrap()
        .push(json!({"type": "message", "role": "user", "content": "next question"}));
    input
}

#[tokio::test]
async fn a_later_create_sends_the_summary_as_a_developer_message_to_a_chat_upstream() {
    let h = chat().await;
    let input = later_input(&h).await;
    let response = h
        .post(CREATE, &json!({"model": "m-json", "input": input}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let messages = last_seen(&h).await.body["messages"].clone();
    let messages = messages.as_array().unwrap();
    assert_eq!(messages[0]["content"], "hello");
    assert_eq!(messages[1]["content"], "and again");
    assert_eq!(messages[2]["role"], "system");
    assert_eq!(
        messages[2]["content"],
        "Summary of the earlier conversation:\nthe answer"
    );
    assert_eq!(messages[3]["content"], "next question");
    assert!(!last_seen(&h).await.body.to_string().contains("agc1."));
}

#[tokio::test]
async fn a_later_create_sends_the_summary_as_a_developer_message_to_a_responses_upstream() {
    let h = responses(vec![]).await;
    let input = later_input(&h).await;
    let response = h
        .post(CREATE, &json!({"model": "m-json", "input": input}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let seen = last_seen(&h).await;
    assert_eq!(seen.path, "/responses");
    let sent = seen.body["input"].as_array().unwrap();
    assert_eq!(sent.len(), 4);
    assert_eq!(sent[2]["type"], "message");
    assert_eq!(sent[2]["role"], "developer");
    assert_eq!(
        sent[2]["content"],
        "Summary of the earlier conversation:\nthe answer"
    );
    assert!(sent.iter().all(|item| item["type"] != "compaction"));
}

#[tokio::test]
async fn a_compact_of_a_compacted_conversation_summarises_the_summary() {
    let h = chat().await;
    let input = later_input(&h).await;
    let (status, _) = compact(&h, &json!({"model": "m-json", "input": input})).await;
    assert_eq!(status, 200);
    let messages = last_seen(&h).await.body["messages"].clone();
    assert!(
        messages
            .to_string()
            .contains("Summary of the earlier conversation:\\nthe answer")
    );
}

#[tokio::test]
async fn a_malformed_gateway_blob_is_a_400_before_any_upstream() {
    let h = responses(vec![ResponsesEndpoint::Compact]).await;
    let not_json = format!(
        "agc1.{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode("nope")
    );
    for blob in ["agc1.%%%", "agc1.", not_json.as_str()] {
        let input = json!([{"type": "compaction", "id": "cmp_1", "encrypted_content": blob}]);
        for path in [CREATE, COMPACT] {
            let response = h
                .post(path, &json!({"model": "m-json", "input": input}))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), 400, "{path} {blob}");
            let body: Value = response.json().await.unwrap();
            assert_eq!(body["error"]["code"], "invalid_compaction_item");
            assert_eq!(body["error"]["param"], "input");
        }
    }
    assert!(h.stub.seen.lock().await.is_empty());
}

#[tokio::test]
async fn a_foreign_compaction_item_goes_only_to_a_responses_upstream() {
    let foreign = json!([
        {"type": "compaction", "id": "cmp_x", "encrypted_content": "gAAAAB-openai"},
        {"type": "message", "role": "user", "content": "next"},
    ]);
    let body = json!({"model": "m-json", "input": foreign});
    for h in [chat().await, anthropic().await] {
        for path in [CREATE, COMPACT] {
            let response = h.post(path, &body).send().await.unwrap();
            assert_eq!(response.status(), 400, "{path}");
            let error: Value = response.json().await.unwrap();
            assert_eq!(error["error"]["code"], "compaction_item_unsupported");
        }
        assert!(h.stub.seen.lock().await.is_empty());
    }
    let h = responses(vec![ResponsesEndpoint::Compact]).await;
    assert_eq!(h.post(CREATE, &body).send().await.unwrap().status(), 200);
    assert_eq!(last_seen(&h).await.body["input"], foreign);
    assert_eq!(h.post(COMPACT, &body).send().await.unwrap().status(), 200);
    let seen = last_seen(&h).await;
    assert_eq!(seen.path, "/responses/compact");
    assert_eq!(seen.body["input"], foreign);
}

#[tokio::test]
async fn compact_needs_an_identity() {
    let h = start(Options::default()).await;
    let response = h
        .client
        .post(format!("{}{COMPACT}", h.base))
        .json(&conversation())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 401);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["error"]["code"], "missing_identity");
    assert!(h.stub.seen.lock().await.is_empty());
}

#[tokio::test]
async fn compact_refuses_an_unknown_model_and_a_missing_input() {
    let h = chat().await;
    let (status, body) = compact(&h, &json!({"model": "nope", "input": "hi"})).await;
    assert_eq!(
        (status, &body["error"]["code"]),
        (404, &json!("model_not_found"))
    );
    let (status, body) = compact(&h, &json!({"model": "m-json"})).await;
    assert_eq!(
        (status, &body["error"]["code"]),
        (400, &json!("invalid_request"))
    );
    assert!(h.stub.seen.lock().await.is_empty());
}

#[tokio::test]
async fn the_budget_applies_to_both_forms_of_compact() {
    let exhausted: Arc<dyn BudgetSource> = Arc::new(FixedBudget(Ok(BudgetDecision::Exhausted)));
    for supports in [vec![ResponsesEndpoint::Compact], vec![]] {
        let h = start(Options {
            supports,
            budget: Some((BudgetMode::Enforce, exhausted.clone())),
            ..Options::default()
        })
        .await;
        let (status, body) = compact(&h, &conversation()).await;
        assert_eq!(status, 402);
        assert_eq!(body["error"]["code"], "budget_exhausted");
        assert!(h.stub.seen.lock().await.is_empty());
        assert!(h.usage.events().await.is_empty());
    }
}

#[tokio::test]
async fn an_emulated_compact_whose_upstream_refuses_passes_the_refusal_on_unmetered() {
    let h = chat().await;
    let (status, _) = compact(&h, &json!({"model": "m-fail", "input": "hi"})).await;
    assert_eq!(status, 429);
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(h.usage.events().await.is_empty());
}

#[tokio::test]
async fn server_held_state_on_a_chat_upstream_is_refused_as_a_create_refuses_it() {
    let h = chat().await;
    let (status, body) = compact(
        &h,
        &json!({"model": "m-json", "previous_response_id": "resp_1"}),
    )
    .await;
    assert_eq!(status, 400);
    assert_eq!(body["error"]["code"], "unsupported_for_model");
}
