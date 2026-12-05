//! `GET /openai/v1/responses/{id}/context` (ADR-AG-0007): the context breakdown of a stored conversation. The total comes
//! from the last turn's usage, the split from the `adam-context` rules, and only the owner can read it. No provider is
//! called and nothing is metered. The memory store stands in for Redis; most chains are written to it directly, so each
//! test states exactly what the store holds.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "common.rs"]
mod common;

use std::sync::Arc;
use std::time::Duration;

use adam_gateway::catalogue::{CountTokenizer, ModelEntry};
use adam_gateway::chat::ChatFlavour;
use adam_gateway::store::{DEFAULT_RETENTION, MemoryResponseStore, ResponseStore, StoredResponse};
use common::{Harness, Options, entry, start};
use serde_json::{Value, json};

const RESPONSES: &str = "/openai/v1/responses";
const KINDS: [&str; 8] = [
    "instructions",
    "tools",
    "user",
    "assistant",
    "reasoning",
    "tool_calls",
    "tool_results",
    "files",
];

/// `m-tok` counts with `o200k_base`; `m-chars` has no tokenizer.
fn models() -> Vec<ModelEntry> {
    let mut counted = entry("m-tok", "tok-model", &["text", "image"]);
    counted.extras.count_tokenizer = Some(CountTokenizer::O200kBase);
    vec![counted, entry("m-chars", "chars-model", &["text"])]
}

async fn gateway(chat: bool) -> (Harness, Arc<MemoryResponseStore>) {
    let store = Arc::new(MemoryResponseStore::new(DEFAULT_RETENTION));
    let harness = start(Options {
        responses: Some(store.clone()),
        models: Some(models()),
        chat: chat.then(ChatFlavour::default),
        ..Options::default()
    })
    .await;
    (harness, store)
}

fn call(
    harness: &Harness,
    method: reqwest::Method,
    path: &str,
    account: &str,
) -> reqwest::RequestBuilder {
    harness
        .client
        .request(method, format!("{}{path}", harness.base))
        .header("x-edge-verified", "1")
        .header("x-account-id", account)
        .header("x-edge-kind", "phone")
}

async fn context(harness: &Harness, account: &str, id: &str) -> (u16, Value) {
    let response = call(
        harness,
        reqwest::Method::GET,
        &format!("{RESPONSES}/{id}/context"),
        account,
    )
    .send()
    .await
    .unwrap();
    let status = response.status().as_u16();
    (status, response.json().await.unwrap())
}

/// Store one response of `account` as a create would: its object, its input items and the id it continued.
async fn put(
    store: &MemoryResponseStore,
    account: &str,
    model: &str,
    (response, inputs, instructions, previous): (Value, Value, Option<&str>, Option<&str>),
) {
    let id = response["id"].as_str().unwrap().to_owned();
    let record = StoredResponse {
        response,
        instructions: instructions.map(str::to_owned),
        model: model.to_owned(),
        provider: "stub".to_owned(),
        provider_model: None,
        background: false,
        previous: previous.map(str::to_owned),
    };
    store
        .put(account, &id, &record, inputs.as_array().unwrap())
        .await
        .unwrap();
}

/// Three turns: a question with an image that the model answers with a tool call, the tool's output that the model
/// reasons about and answers, then a thank-you. The last usage: 900 in (512 cached), 120 out of which 20 reasoning.
async fn three_turns(store: &MemoryResponseStore, account: &str, model: &str) {
    let tools = json!([{"type": "function", "name": "weather", "description": "The weather of a city",
        "parameters": {"type": "object", "properties": {"city": {"type": "string"}}}}]);
    put(
        store,
        account,
        model,
        (
            json!({"id": "resp_t1", "object": "response", "status": "completed", "tools": tools,
                "output": [{"id": "fc_1", "type": "function_call", "call_id": "call_1", "name": "weather",
                    "arguments": "{\"city\":\"Lisbon\"}"}],
                "usage": {"input_tokens": 400, "output_tokens": 30, "total_tokens": 430,
                    "input_tokens_details": {"cached_tokens": 0}}}),
            json!([{"id": "msg_1", "type": "message", "role": "user", "content": [
                {"type": "input_text", "text": "What is the weather where this photo was taken?"},
                {"type": "input_image", "image_url": "data:image/png;base64,AAAA"}]}]),
            Some("You are a weather assistant. Answer in one sentence."),
            None,
        ),
    )
    .await;
    put(
        store,
        account,
        model,
        (
            json!({"id": "resp_t2", "object": "response", "status": "completed", "tools": tools,
                "output": [
                    {"id": "rs_1", "type": "reasoning", "summary": [{"type": "summary_text", "text": "Sunny, 24 degrees."}]},
                    {"id": "msg_2", "type": "message", "role": "assistant",
                        "content": [{"type": "output_text", "text": "It is sunny in Lisbon, 24 degrees."}]}],
                "usage": {"input_tokens": 600, "output_tokens": 90, "total_tokens": 690,
                    "input_tokens_details": {"cached_tokens": 400},
                    "output_tokens_details": {"reasoning_tokens": 60}}}),
            json!([{"id": "fco_1", "type": "function_call_output", "call_id": "call_1",
                "output": "{\"sky\":\"sunny\",\"celsius\":24}"}]),
            Some("You are a weather assistant. Answer in one sentence."),
            Some("resp_t1"),
        ),
    )
    .await;
    put(
        store,
        account,
        model,
        (
            json!({"id": "resp_t3", "object": "response", "status": "completed", "tools": tools,
                "output": [
                    {"id": "rs_2", "type": "reasoning", "summary": []},
                    {"id": "msg_3", "type": "message", "role": "assistant",
                        "content": [{"type": "output_text", "text": "You are welcome."}]}],
                "usage": {"input_tokens": 900, "output_tokens": 120, "total_tokens": 1020,
                    "input_tokens_details": {"cached_tokens": 512},
                    "output_tokens_details": {"reasoning_tokens": 20}}}),
            json!([{"id": "msg_4", "type": "message", "role": "user", "content": "Thanks!"}]),
            Some("You are a weather assistant. Answer in one sentence."),
            Some("resp_t2"),
        ),
    )
    .await;
}

fn tokens(answer: &Value, kind: &str) -> u64 {
    answer["categories"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["kind"] == kind)
        .unwrap()["tokens"]
        .as_u64()
        .unwrap()
}

/// Every category, in order, summing to `used_tokens`.
fn assert_shape(answer: &Value) {
    let categories = answer["categories"].as_array().unwrap();
    let kinds: Vec<&str> = categories
        .iter()
        .map(|c| c["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, KINDS);
    let sum: u64 = categories
        .iter()
        .map(|c| c["tokens"].as_u64().unwrap())
        .sum();
    assert_eq!(sum, answer["used_tokens"].as_u64().unwrap());
    assert_eq!(
        answer["free_tokens"].as_u64().unwrap(),
        answer["context_window"].as_u64().unwrap() - sum
    );
}

/// Nothing was metered and no provider was asked.
async fn nothing_called(harness: &Harness) {
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(harness.usage.events().await.is_empty());
    assert!(harness.stub.seen.lock().await.is_empty());
}

#[tokio::test]
async fn a_chain_on_a_translated_upstream_drops_the_reasoning_from_the_total_and_the_split() {
    let (harness, store) = gateway(true).await;
    three_turns(&store, "acc_a", "m-tok").await;
    let (status, answer) = context(&harness, "acc_a", "resp_t3").await;
    assert_eq!(status, 200, "{answer}");
    assert_eq!(answer["object"], "response.context");
    assert_eq!(answer["response_id"], "resp_t3");
    assert_eq!(answer["model"], "m-tok");
    assert_eq!(answer["context_window"], 262_144);
    assert_eq!(answer["max_output_tokens"], 16_384);
    // The last usage, without the 20 reasoning tokens the rebuilt chain will not send.
    assert_eq!(answer["used_tokens"], 900 + 120 - 20);
    assert_eq!(answer["cached_tokens"], 512);
    assert_eq!(answer["free_tokens"], 262_144 - 1000);
    assert_eq!(answer["split"], "estimated");
    assert_eq!(answer["turns"], 3);
    assert_shape(&answer);
    assert_eq!(tokens(&answer, "reasoning"), 0);
    for kind in [
        "instructions",
        "tools",
        "user",
        "assistant",
        "tool_calls",
        "tool_results",
        "files",
    ] {
        assert!(
            tokens(&answer, kind) > 0,
            "{kind} counted nothing: {answer}"
        );
    }
    // The image's fixed estimate (765) is the largest single part of this conversation.
    assert!(tokens(&answer, "files") > tokens(&answer, "user"));
    nothing_called(&harness).await;
}

#[tokio::test]
async fn on_a_provider_that_keeps_the_chain_the_reasoning_stays_in_the_total_and_the_split() {
    let (harness, store) = gateway(false).await;
    three_turns(&store, "acc_a", "m-tok").await;
    let (status, answer) = context(&harness, "acc_a", "resp_t3").await;
    assert_eq!(status, 200, "{answer}");
    assert_eq!(answer["used_tokens"], 900 + 120);
    assert_shape(&answer);
    // Turns 2 and 3 reasoned 60 and 20 tokens: the largest category after the image.
    assert!(tokens(&answer, "reasoning") > tokens(&answer, "assistant"));
    // An earlier response of the chain answers for the conversation up to it.
    let (status, earlier) = context(&harness, "acc_a", "resp_t2").await;
    assert_eq!(status, 200);
    assert_eq!(
        (earlier["used_tokens"].as_u64(), earlier["turns"].as_u64()),
        (Some(690), Some(2))
    );
    assert_eq!(earlier["cached_tokens"], 400);
    assert_shape(&earlier);
    nothing_called(&harness).await;
}

#[tokio::test]
async fn a_model_with_no_tokenizer_is_split_by_characters() {
    let (harness, store) = gateway(true).await;
    three_turns(&store, "acc_a", "m-chars").await;
    let (status, answer) = context(&harness, "acc_a", "resp_t3").await;
    assert_eq!(status, 200, "{answer}");
    assert_eq!(answer["split"], "estimated_by_characters");
    assert_eq!(answer["used_tokens"], 1000);
    assert_shape(&answer);
}

#[tokio::test]
async fn another_account_an_unknown_id_and_a_broken_chain_are_404() {
    let (harness, store) = gateway(true).await;
    three_turns(&store, "acc_a", "m-tok").await;
    for (account, id) in [
        ("acc_b", "resp_t3"),
        ("acc_a", "resp_nope"),
        ("acc_a", "a:b"),
    ] {
        let (status, answer) = context(&harness, account, id).await;
        assert_eq!(status, 404, "{account} {id}");
        assert_eq!(answer["error"]["code"], "response_not_found");
    }
    // A missing link (expired, deleted): the history cannot be read, as for a continuation.
    store.delete("acc_a", "resp_t1").await.unwrap();
    let (status, answer) = context(&harness, "acc_a", "resp_t3").await;
    assert_eq!(status, 404);
    assert_eq!(answer["error"]["code"], "response_not_found");
    nothing_called(&harness).await;
}

#[tokio::test]
async fn without_a_store_the_read_answers_501_and_without_identity_401() {
    let harness = start(Options {
        models: Some(models()),
        ..Options::default()
    })
    .await;
    let (status, answer) = context(&harness, "acc_a", "resp_t3").await;
    // As the other stored-response reads (`docs/response-store.md`).
    assert_eq!(status, 501);
    assert_eq!(answer["error"]["code"], "response_store_disabled");
    let (with_store, _) = gateway(true).await;
    let anonymous = with_store
        .client
        .get(format!("{}{RESPONSES}/resp_t3/context", with_store.base))
        .send()
        .await
        .unwrap();
    assert_eq!(anonymous.status(), 401);
}

#[tokio::test]
async fn a_response_with_no_usage_or_no_model_cannot_be_broken_down() {
    let (harness, store) = gateway(true).await;
    put(
        &store,
        "acc_a",
        "m-tok",
        (
            json!({"id": "resp_failed", "object": "response", "status": "failed", "output": [], "usage": null}),
            json!([{"type": "message", "role": "user", "content": "hi"}]),
            None,
            None,
        ),
    )
    .await;
    let (status, answer) = context(&harness, "acc_a", "resp_failed").await;
    assert_eq!(status, 400);
    assert_eq!(answer["error"]["code"], "context_unavailable");
    put(
        &store,
        "acc_a",
        "m-gone",
        (
            json!({"id": "resp_gone", "object": "response", "status": "completed", "output": [],
                "usage": {"input_tokens": 5, "output_tokens": 1}}),
            json!([]),
            None,
            None,
        ),
    )
    .await;
    let (status, answer) = context(&harness, "acc_a", "resp_gone").await;
    assert_eq!(status, 404);
    assert_eq!(answer["error"]["code"], "model_not_found");
    // No `cached_tokens` in the usage: null, not zero.
    put(
        &store,
        "acc_a",
        "m-tok",
        (
            json!({"id": "resp_plain", "object": "response", "status": "completed", "output": [],
                "usage": {"input_tokens": 5, "output_tokens": 1}}),
            json!([{"type": "message", "role": "user", "content": "hi"}]),
            None,
            None,
        ),
    )
    .await;
    let (status, answer) = context(&harness, "acc_a", "resp_plain").await;
    assert_eq!(status, 200);
    assert_eq!(answer["cached_tokens"], Value::Null);
    assert_eq!(answer["used_tokens"], 6);
    assert_eq!(tokens(&answer, "user"), 6);
}

#[tokio::test]
async fn the_total_is_the_last_usage_of_a_conversation_the_gateway_stored_itself() {
    let (harness, _) = gateway(false).await;
    let create = |body: Value| {
        call(&harness, reqwest::Method::POST, RESPONSES, "acc_a")
            .json(&body)
            .send()
    };
    assert_eq!(
        create(json!({"model": "m-tok", "input": "hi", "metadata": {"stub_id": "resp_e1"}}))
            .await
            .unwrap()
            .status(),
        200
    );
    // The store is written after the answer: wait for it before continuing.
    for _ in 0..200 {
        if context(&harness, "acc_a", "resp_e1").await.0 == 200 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let second: Value = create(json!({"model": "m-tok", "input": "and then?",
        "previous_response_id": "resp_e1", "metadata": {"stub_id": "resp_e2"}}))
    .await
    .unwrap()
    .json()
    .await
    .unwrap();
    let mut answer = Value::Null;
    for _ in 0..200 {
        let (status, body) = context(&harness, "acc_a", "resp_e2").await;
        if status == 200 {
            answer = body;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let usage = &second["usage"];
    assert_eq!(
        answer["used_tokens"].as_u64().unwrap(),
        usage["input_tokens"].as_u64().unwrap() + usage["output_tokens"].as_u64().unwrap()
    );
    assert_eq!(answer["turns"], 2);
    assert_shape(&answer);
    // The two creates were metered; the context reads were not.
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(harness.usage.events().await.len(), 2);
}
