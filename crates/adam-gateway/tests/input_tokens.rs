//! `POST {openai}/responses/input_tokens` (ADR-AG-0001): the count goes to the upstream that can count it
//! (the fake upstreams of `common.rs` show the path and the body each gets), else the gateway counts with the
//! catalogue's tokenizer. The call is not metered, not limited and not budgeted.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "common.rs"]
mod common;

use std::collections::BTreeMap;
use std::sync::Arc;

use adam_gateway::anthropic::AnthropicSettings;
use adam_gateway::budget::{BudgetDecision, BudgetMode, BudgetSource};
use adam_gateway::catalogue::{CountTokenizer, ModelEntry, ModelExtras};
use adam_gateway::chat::ChatFlavour;
use adam_gateway::config::ModelLimitSection;
use adam_gateway::gemini::GeminiSettings;
use adam_gateway::provider::ResponsesEndpoint;
use adam_gateway::testkit::FixedBudget;
use adam_request_verify::testkit::{FixedClock, MemoryStore};
use common::{Harness, LimitsSetup, Options, entry, start};
use serde_json::{Value, json};

const PATH: &str = "/openai/v1/responses/input_tokens";

fn model(id: &str, provider_model: &str, tokenizer: Option<CountTokenizer>) -> ModelEntry {
    let mut model = entry(id, provider_model, &["text"]);
    model.extras = ModelExtras {
        count_tokenizer: tokenizer,
        ..ModelExtras::default()
    };
    model
}

async fn count(harness: &Harness, body: &Value) -> (u16, Value) {
    let response = harness.post(PATH, body).send().await.unwrap();
    (
        response.status().as_u16(),
        response.json().await.unwrap_or(Value::Null),
    )
}

/// The one request the upstream saw.
async fn seen_once(harness: &Harness) -> common::Seen {
    let seen = harness.stub.seen.lock().await;
    assert_eq!(seen.len(), 1, "exactly one upstream call: {seen:?}");
    seen[0].clone()
}

/// No usage event, even after the gateway's recorder task would have run.
async fn assert_not_metered(harness: &Harness) {
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    assert!(harness.usage.events().await.is_empty());
}

fn counted(tokens: u64) -> Value {
    json!({"object": "response.input_tokens", "input_tokens": tokens})
}

#[tokio::test]
async fn a_responses_upstream_that_declares_it_counts_the_call() {
    let gw = start(Options {
        supports: vec![ResponsesEndpoint::InputTokens],
        models: Some(vec![model("m-json", "json-model", None)]),
        ..Options::default()
    })
    .await;
    let (status, body) = count(
        &gw,
        &json!({"model": "m-json", "input": "hi", "instructions": "be brief", "truncation": "auto"}),
    )
    .await;
    assert_eq!((status, body), (200, counted(123)));
    let seen = seen_once(&gw).await;
    assert_eq!(seen.path, "/responses/input_tokens");
    // The provider's model name, the caller's fields as they came.
    assert_eq!(
        seen.body,
        json!({"model": "json-model", "input": "hi", "instructions": "be brief", "truncation": "auto"})
    );
    assert_eq!(
        seen.headers["authorization"],
        format!("Bearer {}", common::PROVIDER_KEY)
    );
    assert_not_metered(&gw).await;
}

#[tokio::test]
async fn an_upstream_error_comes_back_as_it_is() {
    let gw = start(Options {
        supports: vec![ResponsesEndpoint::InputTokens],
        models: Some(vec![model("m-fail", "fail-model", None)]),
        ..Options::default()
    })
    .await;
    let (status, body) = count(&gw, &json!({"model": "m-fail", "input": "hi"})).await;
    assert_eq!(status, 429);
    assert_eq!(body["error"]["message"], "slow down");
}

#[tokio::test]
async fn a_responses_upstream_that_does_not_declare_it_is_counted_locally() {
    let gw = start(Options {
        models: Some(vec![model(
            "m-json",
            "json-model",
            Some(CountTokenizer::O200kBase),
        )]),
        ..Options::default()
    })
    .await;
    // "Hello, world!" as one user message: 3 + 1 (`user`) + 4 + the primer 3 = 11 (see `the_local_count_...`).
    let (status, body) = count(&gw, &json!({"model": "m-json", "input": "Hello, world!"})).await;
    assert_eq!((status, body), (200, counted(11)));
    assert!(
        gw.stub.seen.lock().await.is_empty(),
        "nothing went upstream"
    );
    assert_not_metered(&gw).await;
}

/// The expected numbers come from Python `tiktoken` 0.14.0 reading the same BPE files (`o200k_base.tiktoken`,
/// `cl100k_base.tiktoken` of the `tiktoken-rs` 0.12.1 crate) with the patterns of `tiktoken_ext/openai_public.py`,
/// and OpenAI's cookbook rule ("How to count tokens with tiktoken"): 3 per message, the role's tokens, the
/// content's tokens, 3 for the reply primer. The tokenizers differ on this text on purpose. The tool is counted as
/// its compact JSON with sorted keys (`json.dumps(sort_keys=True, separators=(",", ":"))`).
#[tokio::test]
async fn the_local_count_is_exact_on_a_fixed_input() {
    let gw = start(Options {
        models: Some(vec![
            model("m-o200k", "json-model", Some(CountTokenizer::O200kBase)),
            model("m-cl100k", "json-model", Some(CountTokenizer::Cl100kBase)),
        ]),
        ..Options::default()
    })
    .await;
    let input = json!([
        {"type": "message", "role": "user",
         "content": [{"type": "input_text", "text": "Naïve café résumé: 日本語のテキスト, Привет мир!"}]},
        {"type": "message", "role": "assistant", "content": "Count them."}
    ]);
    for (model, expected) in [("m-o200k", 41), ("m-cl100k", 47)] {
        let body =
            json!({"model": model, "instructions": "You are a terse assistant.", "input": input});
        assert_eq!(count(&gw, &body).await, (200, counted(expected)), "{model}");
    }
    // A function call, its output and a function tool.
    let body = json!({
        "model": "m-o200k",
        "input": [
            {"type": "function_call", "call_id": "c1", "name": "get_weather", "arguments": "{\"city\":\"Paris\"}"},
            {"type": "function_call_output", "call_id": "c1", "output": "sunny"}
        ],
        "tools": [{"type": "function", "name": "get_weather", "parameters": {"type": "object"}}]
    });
    assert_eq!(count(&gw, &body).await, (200, counted(37)));
    assert_not_metered(&gw).await;
}

#[tokio::test]
async fn a_chat_completions_upstream_is_counted_locally() {
    let gw = start(Options {
        chat: Some(ChatFlavour::default()),
        models: Some(vec![model(
            "m-json",
            "json-model",
            Some(CountTokenizer::O200kBase),
        )]),
        ..Options::default()
    })
    .await;
    let (status, body) = count(&gw, &json!({"model": "m-json", "input": "Hello, world!"})).await;
    assert_eq!((status, body), (200, counted(11)));
    assert!(gw.stub.seen.lock().await.is_empty());
}

#[tokio::test]
async fn without_a_tokenizer_a_local_count_is_a_400_naming_the_model() {
    let gw = start(Options {
        models: Some(vec![model("m-json", "json-model", None)]),
        ..Options::default()
    })
    .await;
    let (status, body) = count(&gw, &json!({"model": "m-json", "input": "hi"})).await;
    assert_eq!(status, 400);
    assert_eq!(body["error"]["code"], "input_tokens_unsupported");
    assert_eq!(body["error"]["type"], "invalid_request_error");
    assert_eq!(body["error"]["param"], "model");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("`m-json`")
    );
}

#[tokio::test]
async fn what_a_local_count_cannot_see_is_refused() {
    let gw = start(Options {
        models: Some(vec![model(
            "m-json",
            "json-model",
            Some(CountTokenizer::O200kBase),
        )]),
        ..Options::default()
    })
    .await;
    for body in [
        json!({"model": "m-json", "input": "hi", "previous_response_id": "resp_1"}),
        json!({"model": "m-json", "input": [{"type": "message", "role": "user",
            "content": [{"type": "input_image", "image_url": "data:image/png;base64,AAAA"}]}]}),
    ] {
        let (status, body) = count(&gw, &body).await;
        assert_eq!(status, 400);
        assert_eq!(body["error"]["code"], "unsupported_for_model");
    }
}

#[tokio::test]
async fn an_anthropic_upstream_gets_the_translated_request_on_count_tokens() {
    let gw = start(Options {
        anthropic: Some(AnthropicSettings::default()),
        models: Some(vec![model("m-json", "json-model", None)]),
        ..Options::default()
    })
    .await;
    let body = json!({"model": "m-json", "instructions": "be brief", "input": "hi",
        "max_output_tokens": 50, "temperature": 0.2,
        "tools": [{"type": "function", "name": "f", "parameters": {"type": "object"}}]});
    assert_eq!(count(&gw, &body).await, (200, counted(77)));
    let seen = seen_once(&gw).await;
    assert_eq!(seen.path, "/messages/count_tokens");
    // What count_tokens takes: no `stream`, `max_tokens` or sampling.
    assert_eq!(
        seen.body,
        json!({"model": "json-model", "system": "be brief",
            "messages": [{"role": "user", "content": [{"type": "text", "text": "hi"}]}],
            "tools": [{"name": "f", "input_schema": {"type": "object"}}]})
    );
    assert_eq!(seen.headers["x-api-key"], common::PROVIDER_KEY);
    assert!(seen.headers.contains_key("anthropic-version"));
    assert_not_metered(&gw).await;
}

#[tokio::test]
async fn an_anthropic_error_comes_back_in_openais_shape() {
    let gw = start(Options {
        anthropic: Some(AnthropicSettings::default()),
        models: Some(vec![model("m-fail", "fail-model", None)]),
        ..Options::default()
    })
    .await;
    let (status, body) = count(&gw, &json!({"model": "m-fail", "input": "hi"})).await;
    assert_eq!(status, 429);
    assert_eq!(body["error"]["code"], "rate_limit_error");
    assert_eq!(body["error"]["message"], "slow down");
}

#[tokio::test]
async fn a_gemini_upstream_gets_the_translated_request_on_count_tokens() {
    let gw = start(Options {
        gemini: Some(GeminiSettings::default()),
        models: Some(vec![model("m-json", "json-model", None)]),
        ..Options::default()
    })
    .await;
    let body = json!({"model": "m-json", "instructions": "be brief", "input": "hi", "max_output_tokens": 50});
    assert_eq!(count(&gw, &body).await, (200, counted(55)));
    let seen = seen_once(&gw).await;
    assert_eq!(seen.path, "/models/json-model:countTokens?");
    assert_eq!(
        seen.body,
        json!({"generateContentRequest": {"model": "models/json-model",
            "systemInstruction": {"parts": [{"text": "be brief"}]},
            "contents": [{"role": "user", "parts": [{"text": "hi"}]}]}})
    );
    assert_eq!(seen.headers["x-goog-api-key"], common::PROVIDER_KEY);
    assert_not_metered(&gw).await;
}

#[tokio::test]
async fn a_gemini_error_comes_back_in_openais_shape() {
    let gw = start(Options {
        gemini: Some(GeminiSettings::default()),
        models: Some(vec![model("m-fail", "fail-model", None)]),
        ..Options::default()
    })
    .await;
    let (status, body) = count(&gw, &json!({"model": "m-fail", "input": "hi"})).await;
    assert_eq!(status, 429);
    assert_eq!(body["error"]["code"], "RESOURCE_EXHAUSTED");
}

#[tokio::test]
async fn a_call_without_identity_is_a_401() {
    let gw = start(Options::default()).await;
    let response = gw
        .client
        .post(format!("{}{PATH}", gw.base))
        .json(&json!({"model": "m-json", "input": "hi"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 401);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["error"]["code"], "missing_identity");
    assert!(gw.stub.seen.lock().await.is_empty());
}

#[tokio::test]
async fn an_unknown_model_is_a_404() {
    let gw = start(Options::default()).await;
    let (status, body) = count(&gw, &json!({"model": "nope", "input": "hi"})).await;
    assert_eq!(status, 404);
    assert_eq!(body["error"]["code"], "model_not_found");
}

#[tokio::test]
async fn a_body_that_is_not_a_request_is_a_400() {
    let gw = start(Options::default()).await;
    for body in [json!([1]), json!({"input": "hi"})] {
        assert_eq!(count(&gw, &body).await.0, 400);
    }
}

#[tokio::test]
async fn the_budget_and_the_limits_do_not_apply_and_no_counter_moves() {
    let spent: Arc<dyn BudgetSource> = Arc::new(FixedBudget(Ok(BudgetDecision::Exhausted)));
    let store = MemoryStore::new();
    let gw = start(Options {
        budget: Some((BudgetMode::Enforce, spent)),
        limits: Some(LimitsSetup {
            window_secs: 60,
            default: Some(ModelLimitSection {
                per_account: Some(1),
                total: None,
            }),
            models: BTreeMap::new(),
            store: store.clone(),
            clock: FixedClock::at(1_900_000_050),
        }),
        models: Some(vec![model(
            "m-json",
            "json-model",
            Some(CountTokenizer::O200kBase),
        )]),
        ..Options::default()
    })
    .await;
    // Three counts, over a limit of one call and with a spent balance: all answered.
    for _ in 0..3 {
        assert_eq!(
            count(&gw, &json!({"model": "m-json", "input": "hi"}))
                .await
                .0,
            200
        );
    }
    // The counter was never touched: the first model call is still within its one call, and it meets the budget.
    let call = gw
        .post(
            "/openai/v1/responses",
            &json!({"model": "m-json", "input": "hi"}),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(call.status(), 402, "the balance is spent for a model call");
    assert_not_metered(&gw).await;
}

#[tokio::test]
async fn counts_do_not_use_up_the_model_limit() {
    let store = MemoryStore::new();
    let gw = start(Options {
        limits: Some(LimitsSetup {
            window_secs: 60,
            default: Some(ModelLimitSection {
                per_account: Some(1),
                total: None,
            }),
            models: BTreeMap::new(),
            store: store.clone(),
            clock: FixedClock::at(1_900_000_050),
        }),
        models: Some(vec![model(
            "m-json",
            "json-model",
            Some(CountTokenizer::O200kBase),
        )]),
        ..Options::default()
    })
    .await;
    for _ in 0..3 {
        assert_eq!(
            count(&gw, &json!({"model": "m-json", "input": "hi"}))
                .await
                .0,
            200
        );
    }
    let call = |n: u8| {
        let gw = &gw;
        async move {
            gw.post(
                "/openai/v1/responses",
                &json!({"model": "m-json", "input": format!("hi {n}")}),
            )
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
        }
    };
    assert_eq!(
        call(1).await,
        200,
        "the one call of the window is still free"
    );
    assert_eq!(call(2).await, 429, "and only model calls use it up");
}
